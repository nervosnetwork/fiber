//! Strict simulation oracles and deterministic coverage accounting for `fiber-dst`.

pub mod canary;
mod contracts;
mod error;
pub mod invariant_engine;
#[cfg(test)]
mod log_tests;
mod shadow;
mod work_budget;

pub(crate) use contracts::CrossModuleContractOracle;
pub(crate) use error::with_error_oracle;
#[cfg(test)]
use error::{decode_64_hex, LogSecrets};
pub use invariant_engine::{
    InvariantEngine, InvariantFamily, InvariantViolation, TickInvariantReport,
};
pub use shadow::ShadowModel;
pub(crate) use work_budget::HotPathWorkBudgetOracle;

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use anyhow::{bail, ensure, Context as _, Result};
use ckb_types::packed::{CellOutput, OutPoint, Script};
use ckb_types::prelude::Unpack;
use fnn::fiber::channel::{ChannelActorState, ChannelActorStateStore};
use fnn::fiber::graph::NetworkGraphStateStore;
use fnn::fiber::payment::PaymentSessionExt;
use fnn::fiber::{ChannelState, Hash256, PaymentStatus};
use fnn::fiber_types::{CloseFlags, NodeId, TlcErrorCode};
use fnn::invoice::{CkbInvoiceStatus, InvoiceStore, PreimageStore};
use fnn::lsp::{LspPaymentDeliveryStatus, LspPaymentDeliveryStore, TenantId};
use fnn::simulation;
use fnn::store::{NodeNamespace, Store};
use fnn::watchtower::WatchtowerStore;

use crate::harness::Harness;
use crate::host::NAMES;

/// Scoped production branch assertion backed by `fnn::sim_mark!` (inspired by TigerBeetle
/// `src/testing/marks.zig`).
///
/// Captures the mark's hit count at creation and verifies at [`MarkGuard::finish`] that the
/// corresponding production branch inside `crates/fiber-lib` executed at least once
/// (`expect_hit`) or never executed (`expect_not_hit`).
#[derive(Debug)]
pub struct MarkGuard {
    name: &'static str,
    start_count: u64,
    expect_hit: bool,
}

impl MarkGuard {
    /// Assert that production branch `sim_mark!(name)` executes at least once before `finish()`.
    pub fn expect_hit(name: &'static str) -> Self {
        Self {
            name,
            start_count: simulation::mark_count(name),
            expect_hit: true,
        }
    }

    /// Assert that production branch `sim_mark!(name)` does NOT execute before `finish()`.
    pub fn expect_not_hit(name: &'static str) -> Self {
        Self {
            name,
            start_count: simulation::mark_count(name),
            expect_hit: false,
        }
    }

    /// Check the mark expectation against hits recorded since creation.
    pub fn finish(self) -> Result<()> {
        let delta = simulation::mark_count(self.name).saturating_sub(self.start_count);
        if self.expect_hit {
            ensure!(
                delta > 0,
                "MarkGuard: expected production mark '{}' to be hit, but count delta was 0",
                self.name
            );
        } else {
            ensure!(
                delta == 0,
                "MarkGuard: expected production mark '{}' NOT to be hit, but count delta was {delta}",
                self.name
            );
        }
        Ok(())
    }
}

/// Armed-vs-fired telemetry for one injectable fault or pause class.
#[derive(Clone, Debug, serde::Serialize)]
pub struct FaultTelemetry {
    /// Stable fault class identifier (e.g. `chaos:crash`, `pause:ForwardFulfill`).
    pub name: String,
    /// Number of times this fault class was armed during the run.
    pub armed: u64,
    /// Number of times this fault class actually fired/took effect.
    pub fired: u64,
}

/// Canonical registry of key Swarm coverage probes tracked by the Coverage Gap / Zero-Hit
/// Reporter so soak runs immediately surface any 0-hit state transitions.
pub const SWARM_COVERAGE_PROBES: &[&str] = &[
    "in_wave_concurrent_chaos_overlapped",
    "in_wave_update_channel_fee_overflow_rejected",
    "in_wave_update_channel_disable_enable_propagated",
    "in_wave_pending_offer_rejected_preserves_existing",
    "cch_lnd_delayed_reordered_stream_events",
    "chaos_cch_source_and_tracker_eviction",
    "cch_restart_accepted_under_pressure",
    "cch_send_btc_open_invoice_protected",
    "chaos_update_channel_fee_overflow_rejected",
    "chaos_dynamic_update_channel",
    "chaos_per_node_clock_skew_and_ntp_step",
    "chaos_wave_amountless_invoice",
    "chaos_wave_manual_hold_settle",
    "chaos_wave_manual_hold_cancel",
    "chaos_wave_manual_hold_expire",
    "gossip_filter_unsubscribe_resubscribe",
    "gossip_stale_spent_trailing_channel_update",
    "gossip_stale_spent_announcement_no_ban",
    "global_oracle_failed_op_atomicity_checked",
    "global_oracle_resource_lifecycle_checked",
    "swarm_revoked_commitment_penalty_swept",
    "chaos_coop_close_reorg",
    "chaos_trampoline_force_close_reorg",
    "chaos_staggered_mpp_deadline_restart",
    "swarm_dynamic_min_fee_rate_1104",
    "resource_oracle_hold_timers_observed",
    "in_wave_dry_run_checked",
    "in_wave_dry_run_concurrent_inflight",
    "in_wave_build_and_send_with_router",
    "in_wave_force_close",
    "in_wave_coop_close_active_tlc",
    "in_wave_conflicting_rpc_real_hold_tlc",
    "in_wave_update_channel_numeric_policy",
    "chaos_mutual_shutdown_tlc_race",
    "peer_shutdown_during_hold_tlc",
    "swarm_midhop_dynamic_channel_update_reroute",
    "stale_backup_remote_force_close_reconciles",
    "swarm_hot_edge_tlc_saturated",
    "in_wave_bidirectional_hot_edge_saturation",
    "cch_lnd_forged_preimage_rejected",
    "in_wave_gossip_maintenance_tick",
    "swarm_variant_trampoline_2hop",
    "swarm_bug20_invoiceless_preimage_oracle_blocked",
    "swarm_bug28_mpp_partial_settle_safe",
    "swarm_bug29_nonhold_mpp_restart_timeout",
    "in_wave_multishard_mpp_split",
    "in_wave_concurrent_mpp_burst",
    "swarm_liquidity_oscillation_settled",
    "chaos_same_hash_relay_restart",
    "chaos_queued_forward_same_hash_restart",
    "in_wave_force_close_reorg",
    "in_wave_force_close_eclipse_opposing_skew",
    "swarm_bug40_build_router_expiry_and_policy",
    "swarm_bug44_early_opening_is_risk_of_penalty",
    "swarm_bug50_self_payment_max_fee_enforced",
    "cch_send_btc_duplicate_rpc_preserves_invoice_event",
    "swarm_partial_core_liveness_verified",
    "swarm_storage_corruption_fail_closed",
];

/// Connected core subgraph mask for `Safety -> Partial-Core Liveness` verification.
///
/// Nodes in `dead_non_core` stay permanently crashed and nodes in `partitioned_non_core` stay
/// permanently isolated from `core_nodes` while the healed core subgraph must still make full
/// payment and force-close settlement progress.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CoreMask {
    pub core_nodes: BTreeSet<usize>,
    pub dead_non_core: BTreeSet<usize>,
    pub partitioned_non_core: BTreeSet<usize>,
}

impl CoreMask {
    pub fn is_core(&self, node: usize) -> bool {
        self.core_nodes.contains(&node)
    }

    pub fn is_dead_non_core(&self, node: usize) -> bool {
        self.dead_non_core.contains(&node)
    }

    pub fn is_partitioned_non_core(&self, node: usize) -> bool {
        self.partitioned_non_core.contains(&node)
    }
}

/// Structured liveness diagnostic separating expected non-core outage loss from true core-subgraph
/// liveness defects.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PendingReason {
    /// Expected: a channel touching a permanently-dead non-core peer is still closing/closed on
    /// the core side without cooperation from the dead peer.
    NonCorePeerDead {
        channel: Hash256,
        core_node: usize,
        dead_peer: usize,
    },
    /// Expected: a channel touching a permanently-partitioned non-core peer cannot progress
    /// off-chain with that peer.
    NonCorePeerPartitioned {
        channel: Hash256,
        core_node: usize,
        partitioned_peer: usize,
    },
    /// Fatal core liveness defect: a channel between two healed core nodes (or a core node's
    /// force-close waiting on-chain settlement) failed to make progress.
    CoreChannelStuck {
        channel: Hash256,
        node_a: usize,
        node_b: usize,
        detail: String,
    },
    /// Fatal core liveness defect: a payment between two healed core nodes failed to reach a final
    /// state.
    CorePaymentStuck {
        payer: usize,
        payment_hash: Hash256,
        status: Option<PaymentStatus>,
    },
    /// Fatal core liveness defect: a core node's watchtower failed to settle/drain a force-closed
    /// channel touching a dead or partitioned non-core peer.
    CoreWatchtowerStalled {
        node: usize,
        channel: Hash256,
        detail: String,
    },
}

impl PendingReason {
    /// Whether this pending reason represents a fatal core-subgraph liveness violation.
    pub fn is_core_blocker(&self) -> bool {
        matches!(
            self,
            Self::CoreChannelStuck { .. }
                | Self::CorePaymentStuck { .. }
                | Self::CoreWatchtowerStalled { .. }
        )
    }
}

/// Evaluates liveness strictly over the healed `CoreMask` subgraph while non-core nodes remain
/// permanently dead or permanently partitioned.
pub struct PartialCoreLivenessOracle;

impl PartialCoreLivenessOracle {
    /// Inspect all core nodes, their channels, core-to-core payments, and force-closed channels
    /// touching dead/partitioned non-core peers, returning structured [`PendingReason`]s.
    pub fn evaluate(
        harness: &Harness,
        mask: &CoreMask,
        core_payments: &[(usize, Hash256)],
        expected_closed_non_core_channels: &[(usize, Hash256)],
    ) -> Result<Vec<PendingReason>> {
        let core_side_settled_on_chain = |st: &fnn::fiber::channel::ChannelActorState| -> bool {
            if !st.is_waiting_onchain_settlement() {
                return true;
            }
            // In Fiber V2 settlement, each party sweeps its own output in turn; while a non-core
            // peer stays dead/partitioned, its successor commitment cell remains live on-chain so
            // `WAITING_ONCHAIN_SETTLEMENT` stays set even after the core watchtower has already
            // swept the core node's balance. Require confirmed `commitment_spend` on-chain!
            st.shutdown_transaction_hash
                .as_ref()
                .is_some_and(|commit_tx| {
                    harness.chain.commitment_spend(commit_tx.clone().into()).is_some()
                })
        };
        let mut reasons = Vec::new();
        for &node in &mask.core_nodes {
            if !harness.node_available(node) {
                reasons.push(PendingReason::CoreChannelStuck {
                    channel: Hash256::default(),
                    node_a: node,
                    node_b: node,
                    detail: format!("core node {} is unexpectedly unavailable", NAMES[node]),
                });
                continue;
            }
            let store = harness.store(node)?;
            for ch in store.get_all_channel_states() {
                let Some(peer) = harness
                    .peers
                    .iter()
                    .position(|pk| *pk == ch.remote_pubkey)
                else {
                    continue;
                };
                if mask.is_core(peer) {
                    if ch.is_waiting_onchain_settlement() {
                        reasons.push(PendingReason::CoreWatchtowerStalled {
                            node,
                            channel: ch.id,
                            detail: format!(
                                "core channel {}-{} still WAITING_ONCHAIN_SETTLEMENT",
                                NAMES[node], NAMES[peer]
                            ),
                        });
                    } else if !ch.is_closed()
                        && (ch.tlc_state.waiting_ack
                            || ch.reestablishing
                            || ch.any_tlc_pending()
                            || !ch.is_ready())
                    {
                        reasons.push(PendingReason::CoreChannelStuck {
                            channel: ch.id,
                            node_a: node,
                            node_b: peer,
                            detail: format!(
                                "state={:?} waiting_ack={} reestablishing={} pending_tlcs={}",
                                ch.state,
                                ch.tlc_state.waiting_ack,
                                ch.reestablishing,
                                ch.any_tlc_pending(),
                            ),
                        });
                    }
                } else if mask.is_dead_non_core(peer) {
                    if ch.is_waiting_onchain_settlement() && !core_side_settled_on_chain(&ch) {
                        reasons.push(PendingReason::CoreWatchtowerStalled {
                            node,
                            channel: ch.id,
                            detail: format!(
                                "force-close touching dead non-core peer {} has no core settlement spend on-chain",
                                NAMES[peer]
                            ),
                        });
                    } else if !ch.is_closed() || ch.is_waiting_onchain_settlement() {
                        reasons.push(PendingReason::NonCorePeerDead {
                            channel: ch.id,
                            core_node: node,
                            dead_peer: peer,
                        });
                    }
                } else if mask.is_partitioned_non_core(peer) {
                    if ch.is_waiting_onchain_settlement() && !core_side_settled_on_chain(&ch) {
                        reasons.push(PendingReason::CoreWatchtowerStalled {
                            node,
                            channel: ch.id,
                            detail: format!(
                                "force-close touching partitioned non-core peer {} has no core settlement spend on-chain",
                                NAMES[peer]
                            ),
                        });
                    } else if !ch.is_closed() || ch.is_waiting_onchain_settlement() {
                        reasons.push(PendingReason::NonCorePeerPartitioned {
                            channel: ch.id,
                            core_node: node,
                            partitioned_peer: peer,
                        });
                    }
                }
            }
        }
        for &(payer, payment_hash) in core_payments {
            let status = harness.payment_status(payer, payment_hash);
            if !status.is_some_and(|st| st.is_final()) {
                reasons.push(PendingReason::CorePaymentStuck {
                    payer,
                    payment_hash,
                    status,
                });
            }
        }
        for &(core_node, ch_id) in expected_closed_non_core_channels {
            match harness.channel(core_node, &ch_id) {
                Some(st)
                    if matches!(st.state, ChannelState::Closed(_))
                        && core_side_settled_on_chain(&st) => {}
                Some(st) => {
                    reasons.push(PendingReason::CoreWatchtowerStalled {
                        node: core_node,
                        channel: ch_id,
                        detail: format!(
                            "expected core-side settled force-close on core node {}, still {:?}",
                            NAMES[core_node], st.state
                        ),
                    });
                }
                None => {
                    reasons.push(PendingReason::CoreChannelStuck {
                        channel: ch_id,
                        node_a: core_node,
                        node_b: core_node,
                        detail: format!(
                            "channel {ch_id} disappeared from core node {} during partial-core liveness",
                            NAMES[core_node]
                        ),
                    });
                }
            }
        }
        Ok(reasons)
    }

    /// Assert that zero fatal core-subgraph blockers remain, returning any expected non-core
    /// pending reasons for telemetry.
    pub fn assert_core_liveness(
        harness: &Harness,
        mask: &CoreMask,
        core_payments: &[(usize, Hash256)],
        expected_closed_non_core_channels: &[(usize, Hash256)],
    ) -> Result<Vec<PendingReason>> {
        let reasons =
            Self::evaluate(harness, mask, core_payments, expected_closed_non_core_channels)?;
        let blockers: Vec<_> = reasons
            .iter()
            .filter(|r| r.is_core_blocker())
            .cloned()
            .collect();
        ensure!(
            blockers.is_empty(),
            "PartialCoreLivenessOracle failed with {} core blocker(s): {blockers:?}",
            blockers.len()
        );
        Ok(reasons)
    }
}

/// Machine-readable report emitted by `--report-json` for mechanical telemetry and determinism gates.
#[derive(Clone, Debug)]
pub struct RunReport {
    /// Human-readable scenario name.
    pub scenario: String,
    /// Seed controlling this simulation run.
    pub seed: u64,
    /// Deterministic CKB-blake2b digest of the complete logical trace.
    pub trace_digest: String,
    /// Deterministic CKB-blake2b digest of persisted node, watchtower, and SDK wallet state.
    pub state_digest: String,
    /// Armed-vs-fired counters for every fault class touched during the run.
    pub faults: Vec<FaultTelemetry>,
    /// General protocol/scenario branch hit counters.
    pub coverage: BTreeMap<String, u64>,
    /// Negative (`never!`) invariant violation counters (all entries must remain `0`).
    pub never_gates: BTreeMap<String, u64>,
}

impl serde::Serialize for RunReport {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeStruct;
        let zero_hit = self.zero_hit_probes();
        let mut st = serializer.serialize_struct("RunReport", 8)?;
        st.serialize_field("scenario", &self.scenario)?;
        st.serialize_field("seed", &self.seed)?;
        st.serialize_field("trace_digest", &self.trace_digest)?;
        st.serialize_field("state_digest", &self.state_digest)?;
        st.serialize_field("faults", &self.faults)?;
        st.serialize_field("coverage", &self.coverage)?;
        st.serialize_field("never_gates", &self.never_gates)?;
        st.serialize_field("zero_hit_probes", &zero_hit)?;
        st.end()
    }
}

impl RunReport {
    /// Return all registered Swarm coverage probe keys that had zero hits during this run.
    pub fn zero_hit_probes(&self) -> Vec<&'static str> {
        SWARM_COVERAGE_PROBES
            .iter()
            .copied()
            .filter(|&key| self.coverage.get(key).copied().unwrap_or(0) == 0)
            .collect()
    }

    /// Format the zero-hit probe summary (`zero_hit_probes=[...]`) for human-readable reports.
    pub fn format_zero_hit_summary(&self) -> String {
        format!("zero_hit_probes=[{}]", self.zero_hit_probes().join(", "))
    }

    /// Enforce honesty telemetry: zero vacuous faults (`armed > 0 && fired == 0`)
    /// and zero `never!` negative gate violations.
    pub fn assert_coverage(&self) -> Result<()> {
        let vacuous: Vec<String> = self
            .faults
            .iter()
            .filter(|f| f.armed > 0 && f.fired == 0)
            .map(|f| format!("{}(armed={}, fired=0)", f.name, f.armed))
            .collect();
        let never_hits: Vec<String> = self
            .never_gates
            .iter()
            .filter(|(_, &count)| count > 0)
            .map(|(k, v)| format!("{k}={v}"))
            .collect();
        if !vacuous.is_empty() || !never_hits.is_empty() {
            bail!(
                "honesty telemetry gate failed: vacuous_faults=[{}] never_violations=[{}]",
                vacuous.join(", "),
                never_hits.join(", ")
            );
        }
        Ok(())
    }
}

/// Complete output of one simulation run, pairing its replay trace with structured telemetry.
#[derive(Clone, Debug)]
pub struct RunOutput {
    /// Logical trace lines emitted by the driver and hosts.
    pub trace: Vec<String>,
    /// Structured telemetry and deterministic state digests for mechanical verification.
    pub report: RunReport,
}

/// Deterministic fault and protocol-branch coverage counters accumulated across one DST run.
#[derive(Clone, Default)]
pub(crate) struct CoverageTracker {
    hits: Rc<RefCell<BTreeMap<String, u64>>>,
    armed: Rc<RefCell<BTreeMap<String, u64>>>,
    fired: Rc<RefCell<BTreeMap<String, u64>>>,
    never_gates: Rc<RefCell<BTreeMap<String, u64>>>,
}

impl CoverageTracker {
    pub(crate) fn hit(&self, key: impl Into<String>) {
        *self.hits.borrow_mut().entry(key.into()).or_insert(0) += 1;
    }

    pub(crate) fn hit_n(&self, key: impl Into<String>, delta: u64) {
        if delta > 0 {
            let mut hits = self.hits.borrow_mut();
            let entry = hits.entry(key.into()).or_insert(0);
            *entry = entry.saturating_add(delta);
        }
    }

    /// Read a branch counter without taking a snapshot of the complete report.
    pub(crate) fn hit_count(&self, key: &str) -> u64 {
        self.hits.borrow().get(key).copied().unwrap_or_default()
    }

    pub(crate) fn add(&self, key: &'static str, delta: u64) {
        if delta > 0 {
            *self.hits.borrow_mut().entry(key.to_string()).or_insert(0) += delta;
        }
    }

    pub(crate) fn arm(&self, key: impl Into<String>) {
        let key = key.into();
        *self.armed.borrow_mut().entry(key.clone()).or_insert(0) += 1;
        self.fired.borrow_mut().entry(key).or_insert(0);
    }

    /// Cancel a speculative arm that was abandoned before its precondition (e.g. payment fulfill)
    /// could ever occur.
    pub(crate) fn disarm(&self, key: impl AsRef<str>) {
        let mut armed = self.armed.borrow_mut();
        if let Some(count) = armed.get_mut(key.as_ref()) {
            *count = count.saturating_sub(1);
        }
    }

    pub(crate) fn record_fired(&self, key: impl Into<String>, delta: u64) {
        let key = key.into();
        self.armed.borrow_mut().entry(key.clone()).or_insert(0);
        *self.fired.borrow_mut().entry(key).or_insert(0) += delta;
    }

    pub(crate) fn register_never_gate(&self, key: impl Into<String>) {
        self.never_gates.borrow_mut().entry(key.into()).or_insert(0);
    }

    pub(crate) fn record_never_violation(&self, key: impl Into<String>) {
        *self.never_gates.borrow_mut().entry(key.into()).or_insert(0) += 1;
    }

    /// Register the canonical set of negative (`never!`) invariant gates for every DST run.
    pub(crate) fn register_default_never_gates(&self) {
        for gate in [
            "never:unexpected_actor_panic",
            "never:forbidden_error_log",
            "never:storage_integrity_violation",
            "never:watchtower_watch_set_missing",
            "never:onion_error_violation",
            "never:balance_conservation_violation",
            "never:double_settlement",
            "never:monotonicity_regression",
            "never:secret_hygiene_violation",
            "never:sdk_mutation_on_rejection",
            "never:duplicate_channel_closed_event",
            "never:orphan_hold_tlc_row",
            "never:stale_opening_record",
            "never:hold_deadline_regression",
            "never:failed_op_atomicity_violation",
            "never:resource_lifecycle_violation",
            "never:musig2_nonce_reuse",
        ] {
            self.register_never_gate(gate);
        }
    }

    pub(crate) fn fault_entries(&self) -> Vec<FaultTelemetry> {
        let armed = self.armed.borrow();
        let fired = self.fired.borrow();
        let mut keys = BTreeSet::new();
        keys.extend(armed.keys().cloned());
        keys.extend(fired.keys().cloned());
        keys.into_iter()
            .map(|name| FaultTelemetry {
                armed: armed.get(&name).copied().unwrap_or(0),
                fired: fired.get(&name).copied().unwrap_or(0),
                name,
            })
            .collect()
    }

    pub(crate) fn snapshot_hits(&self) -> BTreeMap<String, u64> {
        self.hits.borrow().clone()
    }

    pub(crate) fn snapshot_never_gates(&self) -> BTreeMap<String, u64> {
        self.never_gates.borrow().clone()
    }

    pub(crate) fn format_summary(&self) -> String {
        let hits = self.hits.borrow();
        hits.iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join(" ")
    }

    pub(crate) fn zero_hit_probes(&self) -> Vec<&'static str> {
        let hits = self.hits.borrow();
        SWARM_COVERAGE_PROBES
            .iter()
            .copied()
            .filter(|&key| hits.get(key).copied().unwrap_or(0) == 0)
            .collect()
    }

    pub(crate) fn format_zero_hit_summary(&self) -> String {
        format!("zero_hit_probes=[{}]", self.zero_hit_probes().join(", "))
    }
}

pub(crate) fn digest_lines(lines: &[String]) -> String {
    let mut joined = Vec::new();
    for line in lines {
        joined.extend_from_slice(line.as_bytes());
        joined.push(b'\n');
    }
    let hash = fnn::fiber::HashAlgorithm::CkbHash.hash(&joined);
    hex::encode(hash)
}

/// Compute a comprehensive deterministic digest over ALL persisted node stores (including
/// offline nodes read directly from disk), invoice statuses, LSP metadata (tenants, token epochs,
/// deliveries), external watchtower stores, SDK wallet files (`sdk_store.bin` + canonicalized
/// `session_state.json`), and committed on-chain transactions & live UTXOs.
pub(crate) fn compute_state_digest(harness: &Harness) -> String {
    use fnn::lsp::TenantRegistryStore;

    let mut summary = String::new();
    for (node, name) in NAMES.iter().enumerate().take(harness.peers.len()) {
        summary.push_str(&format!("node:{node}\n"));
        if let Ok(store) = harness.store(node) {
            let mut channels = store.get_all_channel_states();
            channels.sort_by_key(|c| c.id);
            let cached_store = CachedChannelStore::from_preloaded(&store, &channels);
            for ch in &channels {
                summary.push_str(&format!(
                    "  ch:{:?} st:{:?} l:{} r:{} cn:{:?} tlcs:{}/{} next:{}/{}\n",
                    ch.id,
                    ch.state,
                    ch.get_local_balance(),
                    ch.get_remote_balance(),
                    ch.get_current_commitment_numbers(),
                    ch.tlc_state.offered_tlcs.tlcs.len(),
                    ch.tlc_state.received_tlcs.tlcs.len(),
                    ch.tlc_state.offered_tlcs.next_tlc_id,
                    ch.tlc_state.received_tlcs.next_tlc_id,
                ));
            }
            let mut sessions = store.get_all_payment_sessions();
            sessions.sort_by_key(|s| s.payment_hash());
            for sess in sessions {
                summary.push_str(&format!(
                    "  pay:{:?} st:{:?} eff:{:?} pre:{}\n",
                    sess.payment_hash(),
                    sess.status,
                    sess.effective_status(&cached_store),
                    sess.payment_preimage().is_some(),
                ));
            }
            for (inv_hash, inv_status) in simulation::all_invoice_statuses(&store) {
                summary.push_str(&format!("  inv:{inv_hash:?} st:{inv_status:?}\n"));
            }
            let mut watched = store.get_watch_channels_with_nodes();
            watched.sort_by_key(|(owner, data)| (format!("{owner:?}"), data.channel_id));
            for (owner, w) in watched {
                summary.push_str(&format!(
                    "  wt:{owner:?}:{:?} rev:{:?} pend:{}/{}/{}\n",
                    w.channel_id,
                    w.revocation_data.as_ref().map(|r| r.commitment_number),
                    w.pending_remote_settlement_data.local_amount,
                    w.pending_remote_settlement_data.remote_amount,
                    w.pending_remote_settlement_data.tlcs.len(),
                ));
            }
            summary.push_str(&format!(
                "  online_db_kv:{}\n",
                simulation::canonical_kv_digest(&store)
            ));
            for tenant_ns in store.hosted_tenant_namespaces() {
                summary.push_str(&format!("  tenant_ns:{tenant_ns:?}\n"));
                let tstore = store.namespaced(tenant_ns);
                let mut tchannels = tstore.get_all_channel_states();
                tchannels.sort_by_key(|c| c.id);
                let cached_tstore = CachedChannelStore::from_preloaded(&tstore, &tchannels);
                for ch in &tchannels {
                    summary.push_str(&format!(
                        "    tch:{:?} st:{:?} l:{} r:{} cn:{:?} next:{}/{}\n",
                        ch.id,
                        ch.state,
                        ch.get_local_balance(),
                        ch.get_remote_balance(),
                        ch.get_current_commitment_numbers(),
                        ch.tlc_state.offered_tlcs.next_tlc_id,
                        ch.tlc_state.received_tlcs.next_tlc_id,
                    ));
                }
                let mut tsessions = tstore.get_all_payment_sessions();
                tsessions.sort_by_key(|s| s.payment_hash());
                for sess in tsessions {
                    summary.push_str(&format!(
                        "    tpay:{:?} st:{:?} eff:{:?}\n",
                        sess.payment_hash(),
                        sess.status,
                        sess.effective_status(&cached_tstore),
                    ));
                }
                for (inv_hash, inv_status) in simulation::all_invoice_statuses(&tstore) {
                    summary.push_str(&format!("    tinv:{inv_hash:?} st:{inv_status:?}\n"));
                }
                summary.push_str(&format!(
                    "    online_tenant_db_kv:{}\n",
                    simulation::canonical_kv_digest(&tstore)
                ));
            }
            if harness.lsp_node == Some(node) {
                let lsp_meta = store.namespaced(NodeNamespace::lsp_metadata());
                if let Ok(mut tenants) = lsp_meta.list_tenants() {
                    tenants.sort_by(|a, b| a.tenant_id.as_str().cmp(b.tenant_id.as_str()));
                    for t in tenants {
                        summary.push_str(&format!(
                            "  lsp_tenant:{} pk:{:?} epoch:{}\n",
                            t.tenant_id, t.tenant_pubkey, t.token_epoch,
                        ));
                    }
                }
                if let Ok(mut pending) = lsp_meta.list_pending_lsp_payment_deliveries() {
                    pending.sort_by_key(|d| {
                        (
                            d.payment_hash,
                            d.tenant_id.as_str().to_owned(),
                            d.private_channel_id,
                        )
                    });
                    for d in pending {
                        summary.push_str(&format!(
                            "  lsp_pending:{:?} tenant:{} ch:{:?} st:{:?}\n",
                            d.payment_hash, d.tenant_id, d.private_channel_id, d.status,
                        ));
                    }
                }
            }
        } else {
            // Reopen offline node store read-only directly from disk so crashed/offline nodes
            // remain covered by deterministic state_digest comparisons.
            let db_path = harness.storage_root.join(name).join("data.sqlite");
            if let Some(raw_digest) = digest_sqlite_kv_readonly(&db_path) {
                summary.push_str(&format!("  offline_db_kv:{raw_digest}\n"));
            }
        }
    }
    if let Some(towers) = &harness.watchtowers {
        for (idx, tower) in towers.iter().enumerate().take(harness.peers.len()) {
            if let Some(tstore) = tower.store.borrow().clone() {
                let mut watched = tstore.get_watch_channels_with_nodes();
                watched.sort_by_key(|(owner, data)| (format!("{owner:?}"), data.channel_id));
                for (owner, w) in watched {
                    summary.push_str(&format!(
                        "ext_wt:{idx}:{owner:?}:{:?} rev:{:?} pend:{}/{}/{}\n",
                        w.channel_id,
                        w.revocation_data.as_ref().map(|r| r.commitment_number),
                        w.pending_remote_settlement_data.local_amount,
                        w.pending_remote_settlement_data.remote_amount,
                        w.pending_remote_settlement_data.tlcs.len(),
                    ));
                }
            }
        }
    }
    for (idx, wallet) in harness.wallets.borrow().iter().enumerate() {
        summary.push_str(&format!(
            "wallet:{idx} online:{} gen:{} refreshes:{} closing_sigs:{} rejections:{}\n",
            wallet.online,
            wallet.generation,
            wallet.token_refreshes,
            wallet.closing_sigs_applied,
            wallet.sdk_rejections_verified,
        ));
        if let Some(wallet_dir) = harness.wallet_dirs.get(idx) {
            let store_path = wallet_dir.join("sdk_store.bin");
            if let Ok(bytes) = std::fs::read(&store_path) {
                let h = hex::encode(fnn::fiber::HashAlgorithm::CkbHash.hash(&bytes));
                summary.push_str(&format!("  sdk_store_bin:{h}\n"));
            }
            let session_path = wallet_dir.join("session_state.json");
            if let Ok(text) = std::fs::read_to_string(&session_path) {
                let canonical = serde_json::from_str::<serde_json::Value>(&text)
                    .map(|val| canonicalize_json(&val))
                    .unwrap_or(text);
                let h = hex::encode(fnn::fiber::HashAlgorithm::CkbHash.hash(canonical.as_bytes()));
                summary.push_str(&format!("  session_state_json:{h}\n"));
            }
        }
    }
    summary.push_str(&harness.chain.digest_summary());
    let hash = fnn::fiber::HashAlgorithm::CkbHash.hash(summary.as_bytes());
    hex::encode(hash)
}

fn digest_sqlite_kv_readonly(db_path: &std::path::Path) -> Option<String> {
    if !crate::sqlite_vfs::db_exists(db_path) {
        return None;
    }
    let conn = crate::sqlite_vfs::open_readonly_connection(db_path).ok()?;
    let mut stmt = conn
        .prepare("SELECT key, value FROM kv_store ORDER BY key ASC")
        .ok()?;
    let mut buf = Vec::new();
    let rows = stmt
        .query_map([], |row| {
            let k: Vec<u8> = row.get(0)?;
            let v: Vec<u8> = row.get(1)?;
            Ok((k, v))
        })
        .ok()?;
    for row in rows.flatten() {
        buf.extend_from_slice(&(row.0.len() as u64).to_le_bytes());
        buf.extend_from_slice(&row.0);
        buf.extend_from_slice(&(row.1.len() as u64).to_le_bytes());
        buf.extend_from_slice(&row.1);
    }
    Some(hex::encode(fnn::fiber::HashAlgorithm::CkbHash.hash(&buf)))
}

fn canonicalize_json(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Object(map) => {
            let mut entries: Vec<(&String, &serde_json::Value)> = map.iter().collect();
            entries.sort_by_key(|(a, _)| *a);
            let parts: Vec<String> = entries
                .into_iter()
                .map(|(k, v)| {
                    format!(
                        "{}:{}",
                        serde_json::to_string(k).unwrap_or_default(),
                        canonicalize_json(v)
                    )
                })
                .collect();
            format!("{{{}}}", parts.join(","))
        }
        serde_json::Value::Array(arr) => {
            let parts: Vec<String> = arr.iter().map(canonicalize_json).collect();
            format!("[{}]", parts.join(","))
        }
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

/// Identifies either a public simulated Fiber node or a hosted LSP tenant endpoint.
#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Endpoint {
    Public(usize),
    Tenant(TenantId),
}

#[allow(dead_code)]
fn endpoint_store(harness: &Harness, endpoint: &Endpoint) -> Result<fnn::store::Store> {
    match endpoint {
        Endpoint::Public(node) => harness.store(*node),
        Endpoint::Tenant(tenant_id) => {
            let lsp_node = harness
                .lsp_node
                .context("Endpoint::Tenant requires a configured LSP node")?;
            let store = harness.store(lsp_node)?;
            Ok(store.namespaced(NodeNamespace::hosted_tenant(tenant_id.as_str())))
        }
    }
}

#[allow(dead_code)]
fn endpoint_channel_state(
    harness: &Harness,
    endpoint: &Endpoint,
    channel_id: &Hash256,
) -> Result<Option<ChannelActorState>> {
    match endpoint {
        Endpoint::Public(node) => Ok(harness.channel(*node, channel_id).map(|rc| (*rc).clone())),
        Endpoint::Tenant(_) => {
            let store = endpoint_store(harness, endpoint)?;
            Ok(store.get_channel_actor_state(channel_id))
        }
    }
}

#[allow(dead_code)]
fn endpoint_payment_status(
    harness: &Harness,
    endpoint: &Endpoint,
    payment_hash: Hash256,
) -> Result<Option<PaymentStatus>> {
    match endpoint {
        Endpoint::Public(node) => Ok(harness.payment_status(*node, payment_hash)),
        Endpoint::Tenant(_) => {
            let store = endpoint_store(harness, endpoint)?;
            Ok(store
                .get_payment_session(payment_hash)
                .map(|session| session.effective_status(&store)))
        }
    }
}

#[allow(dead_code)]
fn endpoint_invoice_status(
    harness: &Harness,
    endpoint: &Endpoint,
    payment_hash: Hash256,
) -> Result<Option<CkbInvoiceStatus>> {
    let store = endpoint_store(harness, endpoint)?;
    Ok(store.get_invoice_status(&payment_hash))
}

#[allow(dead_code)]
fn check_channel_liveness(
    harness: &Harness,
    scope_label: &str,
    state: &ChannelActorState,
    allow_cold_evicted_reestablishing: bool,
) -> Result<()> {
    let channel_id = state.get_id();
    ensure!(
        !state.signing_context.is_awaiting_signature(),
        "LivenessOracle: {scope_label} channel {channel_id} stuck in AwaitingSignature"
    );
    ensure!(
        matches!(
            state.state,
            ChannelState::ChannelReady | ChannelState::Closed(_)
        ),
        "LivenessOracle: {scope_label} channel {channel_id} stuck in non-steady state {:?}",
        state.state
    );
    ensure!(
        !state.reestablishing || allow_cold_evicted_reestablishing,
        "LivenessOracle: {scope_label} channel {channel_id} stuck in reestablishing"
    );
    ensure!(
        state.is_closed() || !state.any_tlc_pending(),
        "LivenessOracle: {scope_label} open channel {channel_id} still has pending TLCs"
    );
    ensure!(
        state.is_closed() || !state.tlc_state.waiting_ack,
        "LivenessOracle: {scope_label} channel {channel_id} stuck waiting_ack"
    );
    if !state.is_closed() {
        ensure!(
            state.session.pending_incoming.is_none(),
            "LivenessOracle: {scope_label} open channel {channel_id} stuck with pending_incoming commitment"
        );
        ensure!(
            state.session.pending_ack.is_none(),
            "LivenessOracle: {scope_label} open channel {channel_id} stuck with pending_ack revocation"
        );
        ensure!(
            state.pending_replay_updates.is_empty(),
            "LivenessOracle: {scope_label} open channel {channel_id} stuck with {} pending_replay_updates",
            state.pending_replay_updates.len()
        );
        ensure!(
            state.retryable_tlc_operations.is_empty(),
            "LivenessOracle: {scope_label} open channel {channel_id} stuck with {} retryable_tlc_operations",
            state.retryable_tlc_operations.len()
        );
        let active_waiting_forwards = state
            .waiting_forward_tlc_tasks
            .keys()
            .filter(|tlc_id| {
                state
                    .tlc_state
                    .get(tlc_id)
                    .is_some_and(|tlc| tlc.removed_reason.is_none())
            })
            .count();
        ensure!(
            active_waiting_forwards == 0,
            "LivenessOracle: {scope_label} open channel {channel_id} stuck with {active_waiting_forwards} active waiting_forward_tlc_tasks"
        );
        ensure!(
            state.session.closing.is_none(),
            "LivenessOracle: {scope_label} open channel {channel_id} stuck with active closing session"
        );
        ensure!(
            state.session.remove_effects.is_empty(),
            "LivenessOracle: {scope_label} open channel {channel_id} stuck with {} unconsumed remove_effects",
            state.session.remove_effects.len()
        );
    }
    ensure!(
        !state.is_waiting_onchain_settlement(),
        "LivenessOracle: {scope_label} channel {channel_id} stuck waiting_onchain_settlement"
    );
    if state.is_closed() {
        let funding_aborted = matches!(
            state.state,
            ChannelState::Closed(flags) if flags.contains(CloseFlags::FUNDING_ABORTED)
        );
        if !funding_aborted {
            ensure!(
                state.shutdown_transaction_hash.is_some(),
                "LivenessOracle: {scope_label} closed channel {channel_id} ({:?}) missing shutdown_transaction_hash",
                state.state
            );
        }
        if let Some(tx_hash) = state.shutdown_transaction_hash.clone() {
            let tx_hash = Hash256::from(tx_hash);
            if matches!(
                state.state,
                ChannelState::Closed(flags)
                    if flags.contains(CloseFlags::UNCOOPERATIVE_LOCAL)
                        || flags.contains(CloseFlags::UNCOOPERATIVE_REMOTE)
            ) {
                ensure!(
                    harness.chain.commitment_settled(tx_hash),
                    "LivenessOracle: {scope_label} uncooperatively closed channel {channel_id} commitment {tx_hash} not settled on chain"
                );
            } else if let Some(funding_outpoint) = state.get_funding_transaction_outpoint() {
                let funding_tx: Hash256 = funding_outpoint.tx_hash().into();
                ensure!(
                    harness.chain.funding_spend(funding_tx) == Some(tx_hash),
                    "LivenessOracle: {scope_label} cooperatively closed channel {channel_id} tx {tx_hash} not confirmed on chain"
                );
            }
        }
    }
    Ok(())
}

fn check_invoice_liveness(
    store: &Store,
    channels: &[ChannelActorState],
    scope_label: &str,
    payment_hash: Hash256,
    status: CkbInvoiceStatus,
) -> Result<()> {
    if matches!(
        status,
        CkbInvoiceStatus::Paid | CkbInvoiceStatus::Cancelled | CkbInvoiceStatus::Expired
    ) {
        let holds = store.get_payment_hold_tlcs(payment_hash);
        ensure!(
            holds.is_empty(),
            "LivenessOracle: {scope_label} terminal invoice {payment_hash} ({status:?}) retains {} payment_hold_tlc record(s)",
            holds.len()
        );
        return Ok(());
    }
    if status != CkbInvoiceStatus::Received {
        return Ok(());
    }
    ensure!(
        store.get_preimage(&payment_hash).is_none(),
        "LivenessOracle: {scope_label} preimage-bearing invoice {payment_hash} remained stuck in Received at quiescence"
    );

    let holds = store.get_payment_hold_tlcs(payment_hash);
    let unresolved_tlcs = channels
        .iter()
        .flat_map(|state| &state.tlc_state.received_tlcs.tlcs)
        .filter(|tlc| tlc.payment_hash == payment_hash && tlc.removed_reason.is_none())
        .count();
    ensure!(
        holds.is_empty() && unresolved_tlcs == 0,
        "LivenessOracle: {scope_label} invoice {payment_hash} retains {} payment_hold_tlc record(s) and {unresolved_tlcs} unresolved received TLC(s)",
        holds.len()
    );
    Ok(())
}

/// Liveness / Escape-Hatch Oracle asserting bounded convergence with zero stuck channels,
/// payments, or hosted LSP deliveries.
#[allow(dead_code)]
pub(crate) struct LivenessOracle;

#[allow(dead_code)]
impl LivenessOracle {
    pub(crate) fn assert_converged(
        harness: &Harness,
        tracked_payments: &[(Endpoint, Hash256)],
        tracked_deliveries: &[Hash256],
    ) -> Result<()> {
        for (node, name) in NAMES.iter().enumerate().take(harness.peers.len()) {
            if !harness.node_available(node) {
                continue;
            }
            let store = harness.store(node)?;
            let label = format!("node {name}");
            let is_lsp = harness.lsp_node == Some(node);
            for state in store.get_all_channel_states() {
                let cold_tenant =
                    is_lsp && is_hosted_tenant_peer(&store, &state.get_remote_pubkey());
                check_channel_liveness(harness, &label, &state, cold_tenant)?;
            }
        }

        if let Some(lsp_node) = harness.lsp_node {
            if harness.node_available(lsp_node) {
                let store = harness.store(lsp_node)?;
                for ns in store.hosted_tenant_namespaces() {
                    let tenant_store = store.namespaced(ns.clone());
                    let label = format!("tenant {ns:?}");
                    for state in tenant_store.get_all_channel_states() {
                        check_channel_liveness(harness, &label, &state, true)?;
                    }
                }
                if !tracked_deliveries.is_empty() {
                    let lsp_store = store.namespaced(NodeNamespace::lsp_metadata());
                    for &payment_hash in tracked_deliveries {
                        let deliveries = lsp_store
                            .list_lsp_payment_deliveries_by_payment_hash(&payment_hash)
                            .map_err(|err| {
                                anyhow::anyhow!(
                                    "LivenessOracle: list deliveries for {payment_hash}: {err}"
                                )
                            })?;
                        ensure!(
                            !deliveries.is_empty(),
                            "LivenessOracle: tracked LSP delivery {payment_hash} missing from store"
                        );
                        for delivery in deliveries {
                            ensure!(
                                delivery.status.is_final(),
                                "LivenessOracle: LSP delivery {payment_hash} stuck in non-final status {:?}",
                                delivery.status
                            );
                        }
                    }
                }
            }
        }

        for (endpoint, payment_hash) in tracked_payments {
            let status = endpoint_payment_status(harness, endpoint, *payment_hash)?;
            ensure!(
                status.is_some_and(|st| st.is_final()),
                "LivenessOracle: payment {payment_hash} on {endpoint:?} not final: {status:?}"
            );
        }

        Self::audit_universal(harness)
    }

    /// Universal end-of-run liveness sweep across ALL channels, ALL payment sessions, ALL
    /// invoice hold ownership / unresolved received TLCs, and ALL pending LSP deliveries.
    pub(crate) fn audit_universal(harness: &Harness) -> Result<()> {
        for (node, name) in NAMES.iter().enumerate().take(harness.peers.len()) {
            if !harness.node_available(node) {
                continue;
            }
            let store = harness.store(node)?;
            let label = format!("node {name}");
            let is_lsp = harness.lsp_node == Some(node);
            let channels = store.get_all_channel_states();
            let cached_store = CachedChannelStore::from_preloaded(&store, &channels);
            for state in &channels {
                let cold_tenant =
                    is_lsp && is_hosted_tenant_peer(&store, &state.get_remote_pubkey());
                check_channel_liveness(harness, &label, state, cold_tenant)?;
            }
            for session in store.get_all_payment_sessions() {
                let eff = session.effective_status(&cached_store);
                ensure!(
                    eff.is_final(),
                    "LivenessOracle: {label} payment {} stuck in non-final status {:?} (stored={:?})",
                    session.payment_hash(),
                    eff,
                    session.status
                );
            }
            for (inv_hash, inv_status) in simulation::all_invoice_statuses(&store) {
                check_invoice_liveness(&store, &channels, &label, inv_hash, inv_status)?;
            }
            audit_watchtower_preimage_preservation(
                harness,
                &store,
                &store,
                &NodeId::local(),
                &label,
                false,
            )?;
            audit_node_network_graph_closed_channels(harness, node, name, &store)?;
        }

        if let Some(lsp_node) = harness.lsp_node {
            if harness.node_available(lsp_node) {
                let store = harness.store(lsp_node)?;
                for ns in store.hosted_tenant_namespaces() {
                    let tenant_store = store.namespaced(ns.clone());
                    let label = format!("tenant {ns:?}");
                    let tchannels = tenant_store.get_all_channel_states();
                    let cached_tstore = CachedChannelStore::from_preloaded(&tenant_store, &tchannels);
                    for state in &tchannels {
                        check_channel_liveness(harness, &label, state, true)?;
                    }
                    for session in tenant_store.get_all_payment_sessions() {
                        let eff = session.effective_status(&cached_tstore);
                        ensure!(
                            eff.is_final(),
                            "LivenessOracle: {label} payment {} stuck in non-final status {:?} (stored={:?})",
                            session.payment_hash(),
                            eff,
                            session.status
                        );
                    }
                    for (inv_hash, inv_status) in simulation::all_invoice_statuses(&tenant_store) {
                        check_invoice_liveness(&tenant_store, &tchannels, &label, inv_hash, inv_status)?;
                    }
                }
                let lsp_store = store.namespaced(NodeNamespace::lsp_metadata());
                let pending = lsp_store
                    .list_pending_lsp_payment_deliveries()
                    .map_err(|err| {
                        anyhow::anyhow!(
                            "LivenessOracle: list_pending_lsp_payment_deliveries: {err}"
                        )
                    })?;
                ensure!(
                    pending.is_empty(),
                    "LivenessOracle: {} pending LSP payment delivery(s) remain non-final at quiescence: {:?}",
                    pending.len(),
                    pending
                        .iter()
                        .map(|d| (d.payment_hash, d.status.clone()))
                        .collect::<Vec<_>>()
                );
            }
        }
        Ok(())
    }
}

/// Universal oracle enforcing the `bug-270c850d` (#1795) / `bug-7a61b748` (#1797) invariant:
/// once a peer has completed opening (`ChannelReady` or beyond) and received the initial
/// `AnnouncementSignatures`, subsequent disconnects/restarts MUST NOT replay
/// `AnnouncementSignatures` to that peer. Legitimate opening-phase replays while the peer is
/// still in `AwaitingChannelReady` are permitted.
pub(crate) struct AnnouncementReplayOracle;

impl AnnouncementReplayOracle {
    pub(crate) fn audit(harness: &Harness) -> Result<()> {
        let nodes = harness.nodes.borrow();
        for (sender, slot) in nodes.iter().enumerate().take(harness.peers.len()) {
            for ev in &slot.sent_announcement_signatures {
                if ev.peer_already_ready && ev.peer_had_received_announcement {
                    bail!(
                        "AnnouncementReplayOracle: node {} replayed AnnouncementSignatures (#{}) to already-ready peer {} for channel {} at +{}ms (peer_had_received_announcement={})",
                        NAMES[sender],
                        ev.send_count_for_channel,
                        NAMES[ev.peer],
                        ev.channel_id,
                        ev.elapsed_ms,
                        ev.peer_had_received_announcement,
                    );
                }
            }
        }
        Ok(())
    }
}

/// Tight rounding/RBF headroom per closing/settlement/penalty transaction (0.01 CKB),
/// replacing the legacy 2 CKB flat slack so fee-rate or dropped-change bugs cannot hide.
const TX_FEE_ROUNDING_SLACK_SHANNONS: u128 = 1_000_000;

/// Universal On-Chain UTXO Liquidation Conservation Oracle.
///
/// For every `Closed` channel on online public nodes and hosted tenants whose funding transaction
/// is confirmed on-chain and settled (`!is_waiting_onchain_settlement()`):
/// 1. Asserts ZERO funds remain stranded in unspent `CommitmentLock` cells for that channel.
/// 2. Audits exact UDT conservation (0 tokens lost or inflated) and bounded-fee CKB conservation
///    (no CKB inflation or unexpected destruction) across the full spend lineage:
///    `funding output -> commitment/closing tx -> settlement/penalty-sweep outputs`.
pub(crate) struct OnChainConservationOracle;

impl OnChainConservationOracle {
    pub(crate) fn audit(harness: &Harness) -> Result<()> {
        let (_, commitment_lock_template, _) = harness.chain.opening_network_scripts();
        let mut audited_funding_outpoints: BTreeSet<(Hash256, u32)> = BTreeSet::new();

        for (node, name) in NAMES.iter().enumerate().take(harness.peers.len()) {
            if !harness.node_available(node) {
                continue;
            }
            let store = harness.store(node)?;
            let scope = format!("node {name}");
            for (_, ch_id, ch_state) in store.get_channel_states(None) {
                if !ch_state.is_closed() {
                    continue;
                }
                let Some(state) = harness.channel(node, &ch_id) else {
                    continue;
                };
                Self::audit_channel(
                    harness,
                    &scope,
                    &state,
                    &commitment_lock_template,
                    &mut audited_funding_outpoints,
                )?;
            }
        }

        if let Some(lsp_node) = harness.lsp_node {
            if harness.node_available(lsp_node) {
                let store = harness.store(lsp_node)?;
                for ns in store.hosted_tenant_namespaces() {
                    let tenant_store = store.namespaced(ns.clone());
                    let scope = format!("tenant {ns:?}");
                    for (_, ch_id, ch_state) in tenant_store.get_channel_states(None) {
                        if !ch_state.is_closed() {
                            continue;
                        }
                        let Some(state) = tenant_store.get_channel_actor_state(&ch_id) else {
                            continue;
                        };
                        Self::audit_channel(
                            harness,
                            &scope,
                            &state,
                            &commitment_lock_template,
                            &mut audited_funding_outpoints,
                        )?;
                    }
                }
            }
        }

        Ok(())
    }

    fn audit_channel(
        harness: &Harness,
        scope: &str,
        state: &ChannelActorState,
        commitment_lock_template: &Script,
        audited: &mut BTreeSet<(Hash256, u32)>,
    ) -> Result<()> {
        if !state.is_closed() || state.is_waiting_onchain_settlement() {
            return Ok(());
        }
        let Some(funding_outpoint) = state.get_funding_transaction_outpoint() else {
            return Ok(());
        };
        let funding_tx_hash: Hash256 = funding_outpoint.tx_hash().into();
        let funding_index: u32 = funding_outpoint.index().unpack();
        if !audited.insert((funding_tx_hash, funding_index)) {
            return Ok(());
        }

        let channel_id = state.get_id();
        let aborted_or_abandoned = matches!(
            state.state,
            ChannelState::Closed(flags)
                if flags.contains(CloseFlags::FUNDING_ABORTED)
                    || flags.contains(CloseFlags::ABANDONED)
        );
        let Some(funding_tx) = harness.chain.confirmed_transaction(funding_tx_hash) else {
            if aborted_or_abandoned {
                return Ok(());
            }
            bail!(
                "OnChainConservationOracle: {scope} settled Closed channel {channel_id} ({:?}) is missing confirmed funding tx {funding_tx_hash}",
                state.state
            );
        };
        let Some(funding_output) = funding_tx.output(funding_index as usize) else {
            bail!(
                "OnChainConservationOracle: {scope} channel {} confirmed funding tx {funding_tx_hash} missing output #{funding_index}",
                state.get_id()
            );
        };
        let funding_output_data = funding_tx
            .outputs_data()
            .get(funding_index as usize)
            .map(|d| d.raw_data().to_vec())
            .unwrap_or_default();

        let Some(close_tx_hash) = harness.chain.confirmed_spend(&funding_outpoint) else {
            if aborted_or_abandoned {
                return Ok(());
            }
            bail!(
                "OnChainConservationOracle: {scope} settled Closed channel {channel_id} ({:?}) funding outpoint {funding_tx_hash}:{funding_index} is still unspent on chain",
                state.state
            );
        };
        let close_tx = harness
            .chain
            .confirmed_transaction(close_tx_hash)
            .with_context(|| {
                format!(
                    "OnChainConservationOracle: {scope} channel {channel_id} missing confirmed close tx {close_tx_hash}"
                )
            })?;

        let funding_ckb = u128::from(Unpack::<u64>::unpack(&funding_output.capacity()));
        let udt_type = funding_output.type_().to_opt();
        let funding_udt =
            decode_cell_udt_amount(udt_type.as_ref(), &funding_output, &funding_output_data);

        let is_commitment_lock = |lock: &Script| -> bool {
            lock.code_hash() == commitment_lock_template.code_hash()
                && lock.hash_type() == commitment_lock_template.hash_type()
        };

        // Walk the confirmed spend lineage starting from `close_tx` through any intermediate
        // `CommitmentLock` settlement successors.
        let mut lineage: Vec<(Hash256, ckb_types::core::TransactionView)> =
            vec![(close_tx_hash, close_tx.clone())];
        let mut visited: BTreeSet<Hash256> = BTreeSet::from([close_tx_hash]);
        let mut internal_outpoints: BTreeSet<(Hash256, u32)> =
            BTreeSet::from([(funding_tx_hash, funding_index)]);

        let commitment_outputs: Vec<(u32, Script)> = close_tx
            .outputs()
            .into_iter()
            .enumerate()
            .filter_map(|(idx, output)| {
                let lock = output.lock();
                is_commitment_lock(&lock).then_some((idx as u32, lock))
            })
            .collect();
        if let Some((_, first_lock)) = commitment_outputs.first() {
            ensure!(
                harness.chain.commitment_settled(close_tx_hash),
                "OnChainConservationOracle: {scope} channel {channel_id} still has stranded unspent CommitmentLock cell(s) descending from commitment {close_tx_hash}"
            );
            let args = first_lock.args().raw_data();
            ensure!(
                args.len() >= 36,
                "OnChainConservationOracle: {scope} channel {channel_id} commitment output has truncated CommitmentLock args ({} < 36)",
                args.len()
            );
            let prefix = &args[..36];
            let mut queue = std::collections::VecDeque::new();
            for &(idx, ref out_lock) in &commitment_outputs {
                if out_lock.args().raw_data().starts_with(prefix) {
                    queue.push_back((close_tx_hash, idx));
                }
            }
            while let Some((cursor_tx, cursor_idx)) = queue.pop_front() {
                let cursor_outpoint = OutPoint::new(cursor_tx.into(), cursor_idx);
                let Some(next_hash) = harness.chain.confirmed_spend(&cursor_outpoint) else {
                    continue;
                };
                internal_outpoints.insert((cursor_tx, cursor_idx));
                if !visited.insert(next_hash) {
                    continue;
                }
                let Some(next_tx) = harness.chain.confirmed_transaction(next_hash) else {
                    bail!(
                        "OnChainConservationOracle: {scope} channel {channel_id} missing confirmed settlement tx {next_hash}"
                    );
                };
                for (idx, output) in next_tx.outputs().into_iter().enumerate() {
                    let next_lock = output.lock();
                    if is_commitment_lock(&next_lock)
                        && next_lock.args().raw_data().starts_with(prefix)
                    {
                        queue.push_back((next_hash, idx as u32));
                    }
                }
                lineage.push((next_hash, next_tx));
            }
        }

        let local_shutdown_fee_rate = state
            .local_shutdown_info
            .as_ref()
            .map(|info| info.fee_rate)
            .unwrap_or(0);
        let remote_shutdown_fee_rate = state
            .remote_shutdown_info
            .as_ref()
            .map(|info| info.fee_rate)
            .unwrap_or(0);
        let is_coop_single = matches!(
            state.state,
            ChannelState::Closed(flags) if flags.contains(CloseFlags::COOPERATIVE)
        ) && lineage.len() == 1;
        let mut max_lineage_fees: u128 = 0;

        let mut extra_in_ckb: u128 = 0;
        let mut extra_in_udt: u128 = 0;
        let mut terminal_out_ckb: u128 = 0;
        let mut terminal_out_udt: u128 = 0;
        let mut extra_in_ckb_by_lock: BTreeMap<[u8; 32], u128> = BTreeMap::new();
        let mut extra_in_udt_by_lock: BTreeMap<[u8; 32], u128> = BTreeMap::new();
        let mut terminal_out_ckb_by_lock: BTreeMap<[u8; 32], u128> = BTreeMap::new();
        let mut terminal_out_udt_by_lock: BTreeMap<[u8; 32], u128> = BTreeMap::new();

        for (tx_idx, (tx_hash, tx)) in lineage.iter().enumerate() {
            let mut tx_in_ckb: u128 = 0;
            let mut tx_in_udt: u128 = 0;
            for input in tx.inputs() {
                let prev = input.previous_output();
                let prev_hash: Hash256 = prev.tx_hash().into();
                let prev_idx: u32 = prev.index().unpack();
                let prev_tx = harness
                    .chain
                    .confirmed_transaction(prev_hash)
                    .with_context(|| {
                        format!(
                            "OnChainConservationOracle: {scope} channel {channel_id} tx {tx_hash} input {prev_hash}:{prev_idx} missing from confirmed chain"
                        )
                    })?;
                let prev_output = prev_tx.output(prev_idx as usize).with_context(|| {
                    format!(
                        "OnChainConservationOracle: {scope} channel {channel_id} tx {tx_hash} input {prev_hash}:{prev_idx} output index out of bounds"
                    )
                })?;
                let prev_data = prev_tx
                    .outputs_data()
                    .get(prev_idx as usize)
                    .map(|d| d.raw_data().to_vec())
                    .unwrap_or_default();
                let in_ckb = u128::from(Unpack::<u64>::unpack(&prev_output.capacity()));
                let in_udt = decode_cell_udt_amount(udt_type.as_ref(), &prev_output, &prev_data);
                tx_in_ckb = tx_in_ckb.saturating_add(in_ckb);
                tx_in_udt = tx_in_udt.saturating_add(in_udt);
                if !internal_outpoints.contains(&(prev_hash, prev_idx)) {
                    let prev_lock_hash: [u8; 32] = prev_output.lock().calc_script_hash().unpack();
                    extra_in_ckb = extra_in_ckb.saturating_add(in_ckb);
                    extra_in_udt = extra_in_udt.saturating_add(in_udt);
                    *extra_in_ckb_by_lock.entry(prev_lock_hash).or_default() += in_ckb;
                    *extra_in_udt_by_lock.entry(prev_lock_hash).or_default() += in_udt;
                }
            }

            let mut tx_out_ckb: u128 = 0;
            let mut tx_out_udt: u128 = 0;
            for (idx, output) in tx.outputs().into_iter().enumerate() {
                let out_idx = idx as u32;
                let outpoint = OutPoint::new((*tx_hash).into(), out_idx);
                if is_commitment_lock(&output.lock()) {
                    ensure!(
                        harness.chain.live_cell(&outpoint).is_none(),
                        "OnChainConservationOracle: {scope} channel {channel_id} left live CommitmentLock cell {tx_hash}:{out_idx} stranded after convergence"
                    );
                }
                let out_data = tx
                    .outputs_data()
                    .get(idx)
                    .map(|d| d.raw_data().to_vec())
                    .unwrap_or_default();
                let out_ckb = u128::from(Unpack::<u64>::unpack(&output.capacity()));
                let out_udt = decode_cell_udt_amount(udt_type.as_ref(), &output, &out_data);
                tx_out_ckb = tx_out_ckb.saturating_add(out_ckb);
                tx_out_udt = tx_out_udt.saturating_add(out_udt);
                if !internal_outpoints.contains(&(*tx_hash, out_idx)) {
                    let out_lock_hash: [u8; 32] = output.lock().calc_script_hash().unpack();
                    terminal_out_ckb = terminal_out_ckb.saturating_add(out_ckb);
                    terminal_out_udt = terminal_out_udt.saturating_add(out_udt);
                    *terminal_out_ckb_by_lock.entry(out_lock_hash).or_default() += out_ckb;
                    *terminal_out_udt_by_lock.entry(out_lock_hash).or_default() += out_udt;
                }
            }

            ensure!(
                tx_in_ckb >= tx_out_ckb,
                "OnChainConservationOracle: {scope} channel {channel_id} tx {tx_hash} inflated CKB (in={tx_in_ckb} < out={tx_out_ckb})"
            );
            let tx_fee = tx_in_ckb - tx_out_ckb;
            let tx_size_bytes = tx.data().serialized_size_in_block() as u128;
            let tx_authorized_rate = if is_coop_single {
                // `build_shutdown_tx` charges BOTH `local_shutdown_fee` and `remote_shutdown_fee`.
                local_shutdown_fee_rate
                    .saturating_add(remote_shutdown_fee_rate)
                    .max(state.commitment_fee_rate)
                    .max(fnn::fiber::channel::DEFAULT_FEE_RATE)
            } else if tx_idx == 0 {
                state
                    .commitment_fee_rate
                    .max(fnn::fiber::channel::DEFAULT_FEE_RATE)
            } else {
                harness
                    .chain
                    .peak_min_fee_rate()
                    .max(fnn::fiber::channel::DEFAULT_FEE_RATE)
                    .max(state.commitment_fee_rate)
                    .saturating_mul(2)
            };
            let authorized_tx_fee = u128::from(tx_authorized_rate)
                .saturating_mul(tx_size_bytes.saturating_add(512))
                .div_ceil(1_000)
                .saturating_add(TX_FEE_ROUNDING_SLACK_SHANNONS);
            max_lineage_fees = max_lineage_fees.saturating_add(authorized_tx_fee);
            ensure!(
                tx_fee <= authorized_tx_fee,
                "OnChainConservationOracle: {scope} channel {channel_id} tx {tx_hash} excessive CKB fee/destruction {tx_fee} > authorized {authorized_tx_fee} (rate={tx_authorized_rate}, size={tx_size_bytes})"
            );
            ensure!(
                tx_out_udt == tx_in_udt,
                "OnChainConservationOracle: {scope} channel {channel_id} tx {tx_hash} violated UDT conservation (in={tx_in_udt} != out={tx_out_udt})"
            );
        }

        let expected_udt = funding_udt.saturating_add(extra_in_udt);
        ensure!(
            terminal_out_udt == expected_udt,
            "OnChainConservationOracle: {scope} channel {channel_id} lineage UDT conservation violated (funding={funding_udt}, extra_in={extra_in_udt}, terminal_out={terminal_out_udt})"
        );
        let total_in_ckb = funding_ckb.saturating_add(extra_in_ckb);
        ensure!(
            total_in_ckb >= terminal_out_ckb,
            "OnChainConservationOracle: {scope} channel {channel_id} lineage inflated CKB (funding={funding_ckb}, extra_in={extra_in_ckb}, terminal_out={terminal_out_ckb})"
        );
        let total_fees = total_in_ckb - terminal_out_ckb;
        // Per-endpoint lock-script attribution on single-tx cooperative closes (CKB & UDT) so
        // swapped, unauthorized-3rd-output, or misattributed closing outputs cannot pass.
        if matches!(state.state, ChannelState::Closed(flags) if flags.contains(CloseFlags::COOPERATIVE))
            && lineage.len() == 1
        {
            let local_script = state
                .local_shutdown_info
                .as_ref()
                .map(|i| i.close_script.clone())
                .unwrap_or_else(|| state.get_local_shutdown_script());
            let remote_script = state
                .remote_shutdown_info
                .as_ref()
                .map(|i| i.close_script.clone())
                .unwrap_or_else(|| state.get_remote_shutdown_script());
            let local_lock_hash: [u8; 32] = local_script.calc_script_hash().unpack();
            let remote_lock_hash: [u8; 32] = remote_script.calc_script_hash().unpack();
            let close_tx = &lineage[0].1;
            ensure!(
                close_tx.inputs().len() == 1,
                "OnChainConservationOracle: {scope} cooperative close {channel_id} has {} inputs (expected 1)",
                close_tx.inputs().len()
            );
            let mut ckb_by_lock: BTreeMap<[u8; 32], u128> = BTreeMap::new();
            let mut udt_by_lock: BTreeMap<[u8; 32], u128> = BTreeMap::new();
            for (idx, output) in close_tx.outputs().into_iter().enumerate() {
                let lock_hash: [u8; 32] = output.lock().calc_script_hash().unpack();
                ensure!(
                    lock_hash == local_lock_hash || lock_hash == remote_lock_hash,
                    "OnChainConservationOracle: {scope} cooperative close {channel_id} output #{idx} paid unauthorized lock_hash {lock_hash:?}"
                );
                let out_ckb = u128::from(Unpack::<u64>::unpack(&output.capacity()));
                *ckb_by_lock.entry(lock_hash).or_default() += out_ckb;
                let out_data = close_tx
                    .outputs_data()
                    .get(idx)
                    .map(|d| d.raw_data().to_vec())
                    .unwrap_or_default();
                let out_udt = decode_cell_udt_amount(udt_type.as_ref(), &output, &out_data);
                *udt_by_lock.entry(lock_hash).or_default() += out_udt;
            }
            if local_lock_hash != remote_lock_hash {
                if udt_type.is_some() {
                    let local_udt = udt_by_lock.get(&local_lock_hash).copied().unwrap_or(0);
                    let remote_udt = udt_by_lock.get(&remote_lock_hash).copied().unwrap_or(0);
                    ensure!(
                        local_udt == state.get_local_balance()
                            && remote_udt == state.get_remote_balance(),
                        "OnChainConservationOracle: {scope} cooperative close {channel_id} UDT attribution mismatch (actual=({local_udt}, {remote_udt}) != expected=({}, {}))",
                        state.get_local_balance(),
                        state.get_remote_balance()
                    );
                    let expected_local_ckb = u128::from(state.local_reserved_ckb_amount);
                    let expected_remote_ckb = u128::from(state.remote_reserved_ckb_amount);
                    ensure!(
                        expected_local_ckb.saturating_add(expected_remote_ckb) == funding_ckb
                            && state
                                .get_local_balance()
                                .saturating_add(state.get_remote_balance())
                                == funding_udt,
                        "OnChainConservationOracle: {scope} cooperative close {channel_id} UDT state sum drift (ckb_reserves={} != {funding_ckb}, udt={} != {funding_udt})",
                        expected_local_ckb.saturating_add(expected_remote_ckb),
                        state
                            .get_local_balance()
                            .saturating_add(state.get_remote_balance())
                    );
                    let local_ckb = ckb_by_lock.get(&local_lock_hash).copied().unwrap_or(0);
                    let remote_ckb = ckb_by_lock.get(&remote_lock_hash).copied().unwrap_or(0);
                    ensure!(
                        local_ckb <= expected_local_ckb
                            && expected_local_ckb - local_ckb <= total_fees
                            && remote_ckb <= expected_remote_ckb
                            && expected_remote_ckb - remote_ckb <= total_fees,
                        "OnChainConservationOracle: {scope} cooperative close {channel_id} UDT CKB-reserve attribution mismatch (actual=({local_ckb}, {remote_ckb}) expected=({expected_local_ckb}, {expected_remote_ckb}) total_fees={total_fees})"
                    );
                } else {
                    let expected_local = state
                        .get_local_balance()
                        .saturating_add(u128::from(state.local_reserved_ckb_amount));
                    let expected_remote = state
                        .get_remote_balance()
                        .saturating_add(u128::from(state.remote_reserved_ckb_amount));
                    ensure!(
                        expected_local.saturating_add(expected_remote) == funding_ckb,
                        "OnChainConservationOracle: {scope} cooperative close {channel_id} CKB state sum drift ({} != {funding_ckb})",
                        expected_local.saturating_add(expected_remote)
                    );
                    let local_ckb = ckb_by_lock.get(&local_lock_hash).copied().unwrap_or(0);
                    let remote_ckb = ckb_by_lock.get(&remote_lock_hash).copied().unwrap_or(0);
                    ensure!(
                        local_ckb <= expected_local
                            && expected_local - local_ckb <= total_fees
                            && remote_ckb <= expected_remote
                            && expected_remote - remote_ckb <= total_fees,
                        "OnChainConservationOracle: {scope} cooperative close {channel_id} CKB attribution mismatch (actual=({local_ckb}, {remote_ckb}) expected=({expected_local}, {expected_remote}) total_fees={total_fees})"
                    );
                }
            } else if udt_type.is_some() {
                let total_udt = udt_by_lock.get(&local_lock_hash).copied().unwrap_or(0);
                let expected_udt = state
                    .get_local_balance()
                    .saturating_add(state.get_remote_balance());
                ensure!(
                    total_udt == expected_udt,
                    "OnChainConservationOracle: {scope} cooperative close {channel_id} shared-lock UDT total mismatch (actual={total_udt} != expected={expected_udt})"
                );
            }
        } else {
            // Non-cooperative close / watchtower settlement / revocation sweep lock attribution:
            // every terminal output MUST pay either an authorized channel endpoint/watchtower lock
            // script or an external fee-provider input lock, and non-endpoint fee providers MUST
            // NOT extract more CKB or UDT than they contributed.
            let mut authorized_endpoint_locks: BTreeSet<[u8; 32]> = BTreeSet::new();
            authorized_endpoint_locks
                .insert(state.get_local_shutdown_script().calc_script_hash().unpack());
            authorized_endpoint_locks.insert(
                state
                    .get_remote_shutdown_script()
                    .calc_script_hash()
                    .unpack(),
            );
            if let Some(info) = &state.local_shutdown_info {
                authorized_endpoint_locks.insert(info.close_script.calc_script_hash().unpack());
            }
            if let Some(info) = &state.remote_shutdown_info {
                authorized_endpoint_locks.insert(info.close_script.calc_script_hash().unpack());
            }
            for settle_pk in [
                state.get_local_channel_public_keys().tlc_base_key,
                state.get_remote_channel_public_keys().tlc_base_key,
            ] {
                let pkh = fnn::fiber_types::HashAlgorithm::CkbHash.hash(settle_pk.serialize());
                let settle_lock = fnn::ckb::contracts::get_script_by_contract(
                    fnn::ckb::contracts::Contract::Secp256k1Lock,
                    &pkh[0..20],
                );
                authorized_endpoint_locks.insert(settle_lock.calc_script_hash().unpack());
            }
            for pk in [state.local_pubkey, state.remote_pubkey] {
                if let Some(node_idx) = harness.peers.iter().position(|peer| *peer == pk) {
                    let wallet_lock = crate::chain::SimulatedChain::wallet_lock_script(
                        fnn::fiber::Privkey::from([(node_idx + 1) as u8; 32]),
                    );
                    authorized_endpoint_locks.insert(wallet_lock.calc_script_hash().unpack());
                }
            }
            if harness
                .watchtowers
                .as_ref()
                .is_some_and(|towers| {
                    harness.watchtower_disks.len() == 1
                        && towers.len() > 1
                        && towers[0].mode == crate::tower::TowerMode::External
                })
            {
                let shared_lock = crate::chain::SimulatedChain::wallet_lock_script(
                    fnn::fiber::Privkey::from([0x57; 32]),
                );
                authorized_endpoint_locks.insert(shared_lock.calc_script_hash().unpack());
            }
            if let Some(lsp_node) = harness.lsp_node {
                use fnn::lsp::TenantRegistryStore;
                let owning_tenants: BTreeSet<String> = harness
                    .store(lsp_node)
                    .ok()
                    .map(|lsp_store| {
                        let lsp_meta = lsp_store.namespaced(NodeNamespace::lsp_metadata());
                        [state.local_pubkey, state.remote_pubkey]
                            .into_iter()
                            .filter_map(|pk| {
                                lsp_meta
                                    .tenant_id_by_tenant_pubkey(&pk)
                                    .ok()
                                    .flatten()
                                    .map(|id| id.as_str().to_string())
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let wallets = harness.wallets.borrow();
                for (idx, wallet) in wallets.iter().enumerate() {
                    let bound = wallet.bound_channels.contains(&channel_id);
                    let owns_tenant = wallet
                        .tenant_id
                        .as_ref()
                        .is_some_and(|tid| owning_tenants.contains(tid.as_str()));
                    if (bound || owns_tenant) && idx < harness.wallet_lock_hashes.len() {
                        authorized_endpoint_locks.insert(harness.wallet_lock_hashes[idx]);
                    }
                }
            }
            for (&lock_hash, &out_ckb) in &terminal_out_ckb_by_lock {
                let out_udt = terminal_out_udt_by_lock
                    .get(&lock_hash)
                    .copied()
                    .unwrap_or(0);
                if authorized_endpoint_locks.contains(&lock_hash) {
                    continue;
                }
                let in_ckb = extra_in_ckb_by_lock.get(&lock_hash).copied().unwrap_or(0);
                let in_udt = extra_in_udt_by_lock.get(&lock_hash).copied().unwrap_or(0);
                ensure!(
                    extra_in_ckb_by_lock.contains_key(&lock_hash),
                    "OnChainConservationOracle: {scope} non-cooperative close {channel_id} terminal output paid unauthorized lock_hash {lock_hash:?} (ckb={out_ckb}, udt={out_udt})"
                );
                ensure!(
                    out_ckb <= in_ckb && out_udt <= in_udt,
                    "OnChainConservationOracle: {scope} non-cooperative close {channel_id} external fee-provider lock {lock_hash:?} gained value (in=({in_ckb},{in_udt}) < out=({out_ckb},{out_udt}))"
                );
            }
        }
        ensure!(
            total_fees <= max_lineage_fees,
            "OnChainConservationOracle: {scope} channel {channel_id} lineage fees {total_fees} exceeded bound {max_lineage_fees} across {} tx(s)",
            lineage.len()
        );
        Ok(())
    }
}

fn decode_cell_udt_amount(udt_type: Option<&Script>, output: &CellOutput, data: &[u8]) -> u128 {
    let Some(expected_udt) = udt_type else {
        return 0;
    };
    if output.type_().to_opt().as_ref() != Some(expected_udt) {
        return 0;
    }
    data.get(..16)
        .and_then(|slice| <[u8; 16]>::try_from(slice).ok())
        .map(u128::from_le_bytes)
        .unwrap_or(0)
}

/// Deterministic resource & DoS-bound snapshot collected from `Harness`.
#[allow(dead_code)]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ResourceSnapshot {
    pub(crate) sim_steps: u64,
    pub(crate) open_channels: BTreeMap<usize, usize>,
    pub(crate) pending_channels: BTreeMap<usize, usize>,
    pub(crate) actor_children: BTreeMap<usize, usize>,
    pub(crate) store_rows: BTreeMap<usize, u64>,
    pub(crate) store_bytes: BTreeMap<usize, u64>,
    pub(crate) sqlite_write_ops: BTreeMap<usize, u64>,
    pub(crate) sqlite_read_ops: BTreeMap<usize, u64>,
    pub(crate) store_logical_reads: BTreeMap<usize, u64>,
    pub(crate) sqlite_batch_commits: BTreeMap<usize, u64>,
    pub(crate) lsp_pending_deliveries: usize,
    pub(crate) lsp_registered_tenants: usize,
    pub(crate) lsp_active_tenants: usize,
}

/// Upper bounds checked between a baseline (`before`) and post-attack (`after`) `ResourceSnapshot`.
#[allow(dead_code)]
#[derive(Clone, Debug, Default)]
pub(crate) struct ResourceLimits {
    pub(crate) max_steps: Option<u64>,
    pub(crate) max_open_channels: Option<usize>,
    pub(crate) max_pending_channels: Option<usize>,
    pub(crate) max_actor_children: Option<usize>,
    pub(crate) max_store_row_growth: Option<u64>,
    pub(crate) max_store_byte_growth: Option<u64>,
    pub(crate) max_sqlite_write_ops: Option<u64>,
    pub(crate) max_sqlite_read_ops: Option<u64>,
    pub(crate) max_store_logical_reads: Option<u64>,
    pub(crate) max_sqlite_batch_commits: Option<u64>,
    pub(crate) max_lsp_pending_deliveries: Option<usize>,
    pub(crate) max_lsp_registered_tenants: Option<usize>,
    pub(crate) max_lsp_active_tenants: Option<usize>,
}

#[allow(dead_code)]
impl ResourceLimits {
    pub(crate) fn check(&self, before: &ResourceSnapshot, after: &ResourceSnapshot) -> Result<()> {
        if let Some(limit) = self.max_steps {
            let delta = after.sim_steps.saturating_sub(before.sim_steps);
            ensure!(
                delta <= limit,
                "ResourceOracle: sim step delta {delta} exceeded max_steps {limit}"
            );
        }
        if let Some(limit) = self.max_open_channels {
            for (&node, &count) in &after.open_channels {
                ensure!(
                    count <= limit,
                    "ResourceOracle: node {} open_channels={count} exceeded limit {limit}",
                    NAMES[node]
                );
            }
        }
        if let Some(limit) = self.max_pending_channels {
            for (&node, &count) in &after.pending_channels {
                ensure!(
                    count <= limit,
                    "ResourceOracle: node {} pending_channels={count} exceeded limit {limit}",
                    NAMES[node]
                );
            }
        }
        if let Some(limit) = self.max_actor_children {
            for (&node, &count) in &after.actor_children {
                ensure!(
                    count <= limit,
                    "ResourceOracle: node {} actor_children={count} exceeded limit {limit}",
                    NAMES[node]
                );
            }
        }
        if let Some(limit) = self.max_store_row_growth {
            for (&node, &after_rows) in &after.store_rows {
                let before_rows = before.store_rows.get(&node).copied().unwrap_or(0);
                let growth = after_rows.saturating_sub(before_rows);
                ensure!(
                    growth <= limit,
                    "ResourceOracle: node {} store_row_growth={growth} ({before_rows} -> {after_rows}) exceeded limit {limit}",
                    NAMES[node]
                );
            }
        }
        if let Some(limit) = self.max_store_byte_growth {
            for (&node, &after_bytes) in &after.store_bytes {
                let before_bytes = before.store_bytes.get(&node).copied().unwrap_or(0);
                let growth = after_bytes.saturating_sub(before_bytes);
                ensure!(
                    growth <= limit,
                    "ResourceOracle: node {} store_byte_growth={growth} ({before_bytes} -> {after_bytes}) exceeded limit {limit}",
                    NAMES[node]
                );
            }
        }
        if let Some(limit) = self.max_sqlite_write_ops {
            for (&node, &after_ops) in &after.sqlite_write_ops {
                let before_ops = before.sqlite_write_ops.get(&node).copied().unwrap_or(0);
                let growth = after_ops.saturating_sub(before_ops);
                ensure!(
                    growth <= limit,
                    "ResourceOracle: node {} sqlite_write_ops_growth={growth} ({before_ops} -> {after_ops}) exceeded limit {limit}",
                    NAMES[node]
                );
            }
        }
        if let Some(limit) = self.max_sqlite_read_ops {
            for (&node, &after_ops) in &after.sqlite_read_ops {
                let before_ops = before.sqlite_read_ops.get(&node).copied().unwrap_or(0);
                let growth = after_ops.saturating_sub(before_ops);
                ensure!(
                    growth <= limit,
                    "ResourceOracle: node {} sqlite_read_ops_growth={growth} ({before_ops} -> {after_ops}) exceeded limit {limit}",
                    NAMES[node]
                );
            }
        }
        if let Some(limit) = self.max_store_logical_reads {
            for (&node, &after_ops) in &after.store_logical_reads {
                let before_ops = before.store_logical_reads.get(&node).copied().unwrap_or(0);
                let growth = after_ops.saturating_sub(before_ops);
                ensure!(
                    growth <= limit,
                    "ResourceOracle: node {} store_logical_reads_growth={growth} ({before_ops} -> {after_ops}) exceeded limit {limit}",
                    NAMES[node]
                );
            }
        }
        if let Some(limit) = self.max_sqlite_batch_commits {
            for (&node, &after_commits) in &after.sqlite_batch_commits {
                let before_commits = before.sqlite_batch_commits.get(&node).copied().unwrap_or(0);
                let growth = after_commits.saturating_sub(before_commits);
                ensure!(
                    growth <= limit,
                    "ResourceOracle: node {} sqlite_batch_commits_growth={growth} ({before_commits} -> {after_commits}) exceeded limit {limit}",
                    NAMES[node]
                );
            }
        }
        if let Some(limit) = self.max_lsp_pending_deliveries {
            ensure!(
                after.lsp_pending_deliveries <= limit,
                "ResourceOracle: lsp_pending_deliveries={} exceeded limit {limit}",
                after.lsp_pending_deliveries
            );
        }
        if let Some(limit) = self.max_lsp_registered_tenants {
            ensure!(
                after.lsp_registered_tenants <= limit,
                "ResourceOracle: lsp_registered_tenants={} exceeded limit {limit}",
                after.lsp_registered_tenants
            );
        }
        if let Some(limit) = self.max_lsp_active_tenants {
            ensure!(
                after.lsp_active_tenants <= limit,
                "ResourceOracle: lsp_active_tenants={} exceeded limit {limit}",
                after.lsp_active_tenants
            );
        }
        Ok(())
    }
}

/// Cross-Endpoint Consistency Oracle auditing payment/invoice bijection, closed-channel on-chain
/// symmetry, zero stranded on-chain settlements, and SQLite index/cache integrity.
#[allow(dead_code)]
pub(crate) struct ConsistencyOracle;

#[allow(dead_code)]
impl ConsistencyOracle {
    pub(crate) fn audit(
        harness: &Harness,
        payments: &[(Endpoint, Endpoint, Hash256)],
        closed_channels: &[(Endpoint, Endpoint, Hash256)],
    ) -> Result<()> {
        // 0. Cryptographic MuSig2 nonce non-reuse across all production local/LSP signers.
        let nonce_reuses = fnn::simulation::musig2_nonce_reuses();
        ensure!(
            nonce_reuses.is_empty(),
            "ConsistencyOracle: detected {} production MuSig2 nonce reuse violation(s) (first pubnonce=0x{})",
            nonce_reuses.len(),
            hex::encode(nonce_reuses[0].0),
        );

        // 1. PaymentStatus::Success <-> CkbInvoiceStatus::Paid bijection and all-or-nothing
        //    settled value invariant.
        for (payer, payee, payment_hash) in payments {
            let pay_status = endpoint_payment_status(harness, payer, *payment_hash)?;
            let inv_status = endpoint_invoice_status(harness, payee, *payment_hash)?;
            let succeeded = pay_status == Some(PaymentStatus::Success);
            let paid = inv_status == Some(CkbInvoiceStatus::Paid);
            ensure!(
                succeeded == paid,
                "ConsistencyOracle: payment/invoice mismatch for {payment_hash}: payer={payer:?} ({pay_status:?}) vs payee={payee:?} ({inv_status:?})"
            );
            let payer_store = endpoint_store(harness, payer)?;
            if let Some(session) = payer_store.get_payment_session(*payment_hash) {
                let attempts = payer_store.get_attempts(session.session_key());
                let successful_attempts: Vec<_> =
                    attempts.iter().filter(|a| a.is_success()).collect();
                if succeeded {
                    let payee_invoice = endpoint_store(harness, payee)?.get_invoice(payment_hash);
                    let required_amount = payee_invoice
                        .as_ref()
                        .and_then(|inv| inv.amount())
                        .unwrap_or(session.request.amount);
                    let settled_amount: u128 = successful_attempts.iter().fold(0u128, |acc, a| {
                        acc.saturating_add(a.route.receiver_amount())
                    });
                    let max_allowed = if session
                        .request
                        .trampoline_hops
                        .as_ref()
                        .is_none_or(Vec::is_empty)
                    {
                        session.request.amount
                    } else {
                        session
                            .request
                            .amount
                            .saturating_add(session.request.max_fee_amount.unwrap_or(session.request.amount))
                    };
                    ensure!(
                        !successful_attempts.is_empty()
                            && settled_amount >= required_amount
                            && settled_amount <= max_allowed,
                        "ConsistencyOracle: paid payment {payment_hash} settled mismatched value (settled={settled_amount}, required={required_amount}, max_allowed={max_allowed}, attempts={})",
                        successful_attempts.len()
                    );
                } else {
                    ensure!(
                        successful_attempts.is_empty(),
                        "ConsistencyOracle: non-succeeded payment {payment_hash} ({pay_status:?}) retained {} successful attempt(s) — full rollback violated",
                        successful_attempts.len()
                    );
                }
            }
            if succeeded
                && (matches!(payer, Endpoint::Tenant(_)) || matches!(payee, Endpoint::Tenant(_)))
            {
                if let Some(lsp_node) = harness.lsp_node {
                    if harness.node_available(lsp_node) {
                        let lsp_store = harness
                            .store(lsp_node)?
                            .namespaced(NodeNamespace::lsp_metadata());
                        let deliveries = lsp_store
                            .list_lsp_payment_deliveries_by_payment_hash(payment_hash)
                            .map_err(|err| {
                                anyhow::anyhow!(
                                    "ConsistencyOracle: list LSP deliveries for {payment_hash}: {err}"
                                )
                            })?;
                        if matches!(payer, Endpoint::Public(_))
                            && matches!(payee, Endpoint::Tenant(_))
                        {
                            ensure!(
                                !deliveries.is_empty(),
                                "ConsistencyOracle: succeeded public->tenant payment {payment_hash} missing LSP delivery row"
                            );
                        }
                        if !deliveries.is_empty() {
                            ensure!(
                                deliveries.iter().any(|d| matches!(
                                    d.status,
                                    LspPaymentDeliveryStatus::Succeeded
                                )),
                                "ConsistencyOracle: succeeded tenant payment {payment_hash} has no Succeeded LSP delivery"
                            );
                            ensure!(
                                deliveries.iter().all(|d| d.status.is_final()),
                                "ConsistencyOracle: succeeded tenant payment {payment_hash} has non-final LSP delivery"
                            );
                        }
                    }
                }
            }
        }

        // 2. Closed channel symmetry & on-chain spend verification.
        for (ep_a, ep_b, channel_id) in closed_channels {
            let state_a =
                endpoint_channel_state(harness, ep_a, channel_id)?.with_context(|| {
                    format!("ConsistencyOracle: missing closed channel {channel_id} on {ep_a:?}")
                })?;
            let state_b =
                endpoint_channel_state(harness, ep_b, channel_id)?.with_context(|| {
                    format!("ConsistencyOracle: missing closed channel {channel_id} on {ep_b:?}")
                })?;
            ensure!(
                state_a.is_closed() && state_b.is_closed(),
                "ConsistencyOracle: channel {channel_id} not closed on both endpoints ({ep_a:?}={:?}, {ep_b:?}={:?})",
                state_a.state,
                state_b.state
            );
            ensure!(
                state_a.shutdown_transaction_hash.is_some()
                    && state_a.shutdown_transaction_hash == state_b.shutdown_transaction_hash,
                "ConsistencyOracle: channel {channel_id} shutdown_transaction_hash mismatch ({ep_a:?}={:?}, {ep_b:?}={:?})",
                state_a.shutdown_transaction_hash,
                state_b.shutdown_transaction_hash
            );
            let close_tx = Hash256::from(
                state_a
                    .shutdown_transaction_hash
                    .clone()
                    .expect("verified Some"),
            );
            if let Some(funding_outpoint) = state_a
                .get_funding_transaction_outpoint()
                .or_else(|| state_b.get_funding_transaction_outpoint())
            {
                let funding_tx: Hash256 = funding_outpoint.tx_hash().into();
                ensure!(
                    harness.chain.funding_spend(funding_tx) == Some(close_tx),
                    "ConsistencyOracle: channel {channel_id} closing tx {close_tx} does not match on-chain funding spend {:?}",
                    harness.chain.funding_spend(funding_tx)
                );
            }
            let uncooperative = matches!(
                state_a.state,
                ChannelState::Closed(flags)
                    if flags.contains(CloseFlags::UNCOOPERATIVE_LOCAL)
                        || flags.contains(CloseFlags::UNCOOPERATIVE_REMOTE)
            ) || matches!(
                state_b.state,
                ChannelState::Closed(flags)
                    if flags.contains(CloseFlags::UNCOOPERATIVE_LOCAL)
                        || flags.contains(CloseFlags::UNCOOPERATIVE_REMOTE)
            );
            if uncooperative {
                ensure!(
                    harness.chain.commitment_settled(close_tx),
                    "ConsistencyOracle: uncooperative close {close_tx} for channel {channel_id} is not settled on chain"
                );
            }
        }

        // 3 & 4. Zero stranded waiting_onchain_settlement + payment-hash index + cache integrity
        // across all online public nodes and all hosted tenant namespaces.
        for (node, name) in NAMES.iter().enumerate().take(harness.peers.len()) {
            if !harness.node_available(node) {
                continue;
            }
            let store = harness.store(node)?;
            let label = format!("node {name}");
            audit_store_scope(&store, Some(harness.peers[node]), &label)?;
            audit_node_network_graph_closed_channels(harness, node, name, &store)?;
        }
        if let Some(lsp_node) = harness.lsp_node {
            if harness.node_available(lsp_node) {
                use fnn::lsp::TenantRegistryStore;
                let store = harness.store(lsp_node)?;
                let lsp_meta = store.namespaced(NodeNamespace::lsp_metadata());
                let tenant_pubkeys: Vec<(NodeNamespace, fnn::fiber::Pubkey)> = lsp_meta
                    .list_tenants()
                    .unwrap_or_default()
                    .into_iter()
                    .map(|t| {
                        (
                            NodeNamespace::hosted_tenant(t.tenant_id.as_str()),
                            t.tenant_pubkey,
                        )
                    })
                    .collect();
                for ns in store.hosted_tenant_namespaces() {
                    let tenant_store = store.namespaced(ns.clone());
                    let label = format!("tenant {ns:?}");
                    let pk = tenant_pubkeys
                        .iter()
                        .find(|(k, _)| *k == ns)
                        .map(|(_, pk)| *pk);
                    audit_store_scope(&tenant_store, pk, &label)?;
                }
            }
        }

        Ok(())
    }
}

pub(crate) fn audit_store_scope(
    store: &fnn::store::Store,
    node_pubkey: Option<fnn::fiber::Pubkey>,
    label: &str,
) -> Result<()> {
    let all_channels = store.get_all_channel_states();
    let mut channel_ids: BTreeSet<Hash256> = BTreeSet::new();
    let mut peers_seen: BTreeSet<fnn::fiber::Pubkey> = BTreeSet::new();
    for state in &all_channels {
        let channel_id = state.get_id();
        channel_ids.insert(channel_id);
        peers_seen.insert(state.get_remote_pubkey());
        ensure!(
            !state.is_waiting_onchain_settlement(),
            "ConsistencyOracle: {label} channel {channel_id} has stranded waiting_onchain_settlement"
        );
        if let Some(matches) = simulation::cached_channel_matches_disk(store, &channel_id) {
            ensure!(
                matches,
                "ConsistencyOracle: {label} channel {channel_id} cache diverges from disk"
            );
        }
        if state.state == ChannelState::ChannelReady {
            let peer_ids = store.get_channel_ids_by_pubkey(&state.get_remote_pubkey());
            ensure!(
                peer_ids.contains(&channel_id),
                "ConsistencyOracle: {label} ChannelReady {channel_id} missing from peer-to-channel index"
            );
            if let Some(outpoint) = state.get_funding_transaction_outpoint() {
                let indexed = simulation::indexed_funding_outpoints(store, &channel_id);
                ensure!(
                    indexed.len() == 1 && indexed.contains(&outpoint),
                    "ConsistencyOracle: {label} ChannelReady {channel_id} funding outpoint index={indexed:?} expected=[{outpoint:?}]"
                );
            }
        }
    }
    for peer in peers_seen {
        for indexed_id in store.get_channel_ids_by_pubkey(&peer) {
            ensure!(
                channel_ids.contains(&indexed_id),
                "ConsistencyOracle: {label} peer-to-channel index references missing channel {indexed_id}"
            );
        }
    }
    let all_sessions = store.get_all_payment_sessions();
    let mut succeeded_sessions_by_hash: BTreeMap<
        Hash256,
        BTreeSet<fnn::fiber_types::PaymentSessionKey>,
    > = BTreeMap::new();
    let cached_store = CachedChannelStore::from_preloaded(store, &all_channels);
    let mut effective_statuses: Vec<PaymentStatus> = Vec::with_capacity(all_sessions.len());
    for session in &all_sessions {
        let eff = session.effective_status(&cached_store);
        if eff == PaymentStatus::Success {
            succeeded_sessions_by_hash
                .entry(session.payment_hash())
                .or_default()
                .insert(session.session_key());
        }
        effective_statuses.push(eff);
    }
    for (session, eff) in all_sessions.iter().zip(effective_statuses) {
        if session.status.is_final() {
            ensure!(
                eff == session.status,
                "ConsistencyOracle: {label} payment {} final stored status {:?} diverges from effective_status {:?}",
                session.payment_hash(),
                session.status,
                eff
            );
        }
        if eff == PaymentStatus::Success {
            use fnn::fiber::payment::SendPaymentDataExt;
            let preimage = session.payment_preimage();
            ensure!(
                preimage.is_some(),
                "ConsistencyOracle: {label} succeeded payment {} is missing persisted payment_preimage",
                session.payment_hash()
            );
            let preimage = preimage.expect("checked Some");
            ensure!(
                Hash256::from(session.request.hash_algorithm().hash(preimage))
                    == session.payment_hash(),
                "ConsistencyOracle: {label} succeeded payment {} preimage does not match payment_hash",
                session.payment_hash()
            );
            let attempts = store.get_attempts(session.session_key());
            let all_attempts_final = attempts.iter().all(|a| a.status.is_final());
            let successful_attempts: Vec<_> =
                attempts.iter().filter(|a| a.is_success()).collect();
            if all_attempts_final {
                ensure!(
                    !successful_attempts.is_empty(),
                    "ConsistencyOracle: {label} succeeded payment {} has zero successful attempts",
                    session.payment_hash()
                );
                let total_sent: u128 = successful_attempts.iter().fold(0u128, |acc, a| {
                    acc.saturating_add(a.route.nodes.first().map_or(0, |n| n.amount))
                });
                let receiver_delivered: u128 = successful_attempts.iter().fold(0u128, |acc, a| {
                    acc.saturating_add(a.route.nodes.last().map_or(0, |n| n.amount))
                });
                ensure!(
                    receiver_delivered >= session.request.amount,
                    "ConsistencyOracle: {label} succeeded payment {} underpaid receiver (receiver_delivered={receiver_delivered} < request.amount={})",
                    session.payment_hash(),
                    session.request.amount
                );
                let max_allowed = if session
                    .request
                    .trampoline_hops
                    .as_ref()
                    .is_none_or(Vec::is_empty)
                {
                    session.request.amount
                } else {
                    session
                        .request
                        .amount
                        .saturating_add(session.request.max_fee_amount.unwrap_or(u128::MAX))
                };
                ensure!(
                    receiver_delivered <= max_allowed,
                    "ConsistencyOracle: {label} succeeded payment {} overpaid receiver (receiver_delivered={receiver_delivered} > max_allowed={max_allowed})",
                    session.payment_hash()
                );
                ensure!(
                    total_sent >= receiver_delivered,
                    "ConsistencyOracle: {label} succeeded payment {} sent less than delivered (total_sent={total_sent} < receiver_delivered={receiver_delivered})",
                    session.payment_hash()
                );
                if let Some(max_fee) = session.request.max_fee_amount {
                    let total_fee = total_sent.saturating_sub(receiver_delivered);
                    ensure!(
                        total_fee <= max_fee,
                        "ConsistencyOracle: {label} succeeded payment {} overpaid fee (total_fee={total_fee} > max_fee_amount={max_fee})",
                        session.payment_hash()
                    );
                }
            } else {
                // `observe_tlc_preimages` can mark `PaymentStatus::Success` before all shard
                // `OnRemoveTlcEvent` completions settle; still require at least one attempt with
                // a matching preimage or success status.
                ensure!(
                    attempts.iter().any(|a| a.is_success() || a.preimage.is_some()),
                    "ConsistencyOracle: {label} succeeded payment {} has neither successful nor preimage-bearing attempts",
                    session.payment_hash()
                );
            }
        }
        if eff == PaymentStatus::Failed {
            ensure!(
                session.payment_preimage().is_none(),
                "ConsistencyOracle: {label} failed payment {} leaked preimage in persisted session",
                session.payment_hash()
            );
            let attempts = store.get_attempts(session.session_key());
            ensure!(
                !attempts.iter().any(|a| a.is_success()),
                "ConsistencyOracle: {label} failed payment {} retained a successful attempt — rollback violated",
                session.payment_hash()
            );
            if let Some(pubkey) = node_pubkey {
                let pruned_list =
                    simulation::pruned_payer_offered_fulfills(pubkey, session.payment_hash());
                if !pruned_list.is_empty() {
                    let sibling_succeeded = succeeded_sessions_by_hash
                        .get(&session.payment_hash())
                        .is_some_and(|keys| keys.iter().any(|k| *k != session.session_key()));
                    for pruned in pruned_list {
                        let matches_attempt = attempts.iter().any(|a| {
                            a.id == pruned.attempt_id
                                && match (&pruned.funding_outpoint, a.route.nodes.first()) {
                                    (Some(op), Some(first_hop)) => &first_hop.channel_outpoint == op,
                                    _ => !sibling_succeeded,
                                }
                        });
                        if matches_attempt || (attempts.is_empty() && !sibling_succeeded) {
                            bail!(
                                "ConsistencyOracle: {label} failed payment {} has pruned fulfilled offered TLC {} (attempt={}) on channel {} (amount={}) — rollback violated",
                                session.payment_hash(),
                                pruned.tlc_id,
                                pruned.attempt_id,
                                pruned.channel,
                                pruned.amount
                            );
                        }
                    }
                }
            }
            for state in &all_channels {
                let channel_id = state.get_id();
                for tlc in &state.core.tlc_state.offered_tlcs.tlcs {
                    if tlc.payment_hash != session.payment_hash() || tlc.attempt_id.is_none() {
                        continue;
                    }
                    let fulfilled = tlc_is_fulfilled(store, &channel_id, tlc);
                    ensure!(
                        !fulfilled,
                        "ConsistencyOracle: {label} failed payment {} has fulfilled offered TLC {} on channel {channel_id} (amount={}) — rollback violated",
                        session.payment_hash(),
                        tlc.id(),
                        tlc.amount
                    );
                }
            }
        }
        if eff == PaymentStatus::Created {
            let attempts = store.get_attempts(session.session_key());
            ensure!(
                attempts.is_empty() || !attempts.iter().all(|a| a.is_failed()),
                "ConsistencyOracle: {label} zombie Created payment {} has {} attempt(s) all in Failed status",
                session.payment_hash(),
                attempts.len()
            );
        }
    }
    simulation::verify_all_store_invariants(store)
        .map_err(|err| anyhow::anyhow!("ConsistencyOracle: {label} store invariants: {err}"))?;
    audit_cch_orders(store, Some(store), label)?;
    audit_payment_sessions_no_invalid_onion(store, label)?;
    audit_no_orphan_hold_tlcs(store, &all_channels, label)?;
    audit_invoice_settlement_integrity(store, node_pubkey, &all_channels, label)?;
    Ok(())
}

pub(crate) fn audit_cch_orders(
    store: &fnn::store::Store,
    fiber_store: Option<&fnn::store::Store>,
    label: &str,
) -> Result<()> {
    use fnn::cch::CchOrderStore;
    use fnn::fiber_types::{CchInvoice, CchOrderStatus, HashAlgorithm};
    for hash in store.get_cch_order_keys_iter() {
        let order = store.get_cch_order(&hash).map_err(|err| {
            anyhow::anyhow!("ConsistencyOracle: {label} failed to decode CchOrder {hash}: {err}")
        })?;
        ensure!(
            order.payment_hash == hash,
            "ConsistencyOracle: {label} CchOrder key {hash} does not match order.payment_hash {}",
            order.payment_hash
        );
        ensure!(
            store.get_receive_btc_order_creation(&hash).is_err(),
            "ConsistencyOracle: {label} CchOrder {hash} coexists with stale ReceiveBtcOrderCreation intent"
        );
        ensure!(
            store.get_send_btc_order_creation(&hash).is_err(),
            "ConsistencyOracle: {label} CchOrder {hash} coexists with stale SendBtcOrderCreation intent"
        );
        match order.status {
            CchOrderStatus::Success => {
                let preimage = order.payment_preimage.ok_or_else(|| {
                    anyhow::anyhow!(
                        "ConsistencyOracle: {label} succeeded CchOrder {hash} is missing payment_preimage"
                    )
                })?;
                ensure!(
                    Hash256::from(HashAlgorithm::Sha256.hash(preimage)) == hash,
                    "ConsistencyOracle: {label} succeeded CchOrder {hash} preimage hash mismatch"
                );
            }
            CchOrderStatus::OutgoingSuccess => {
                let preimage = order.payment_preimage.ok_or_else(|| {
                    anyhow::anyhow!(
                        "ConsistencyOracle: {label} OutgoingSuccess CchOrder {hash} is missing payment_preimage"
                    )
                })?;
                ensure!(
                    Hash256::from(HashAlgorithm::Sha256.hash(preimage)) == hash,
                    "ConsistencyOracle: {label} OutgoingSuccess CchOrder {hash} preimage hash mismatch"
                );
            }
            CchOrderStatus::Failed => {
                ensure!(
                    order.payment_preimage.is_none(),
                    "ConsistencyOracle: {label} failed CchOrder {hash} leaked payment_preimage"
                );
            }
            CchOrderStatus::Pending
            | CchOrderStatus::IncomingAccepted
            | CchOrderStatus::OutgoingInFlight => {
                ensure!(
                    order.payment_preimage.is_none(),
                    "ConsistencyOracle: {label} non-settled {:?} CchOrder {hash} leaked payment_preimage",
                    order.status
                );
            }
        }
        if let Some(fstore) = fiber_store {
            match (&order.incoming_invoice, order.status) {
                (
                    CchInvoice::Lightning(_),
                    CchOrderStatus::Pending | CchOrderStatus::IncomingAccepted,
                ) => {
                    if let Some(session) = fstore.get_payment_session(hash) {
                        ensure!(
                            session.effective_status(fstore) != PaymentStatus::Success,
                            "ConsistencyOracle: {label} {:?} ReceiveBTC CchOrder {hash} already has SUCCEEDED Fiber payment session",
                            order.status
                        );
                    }
                }
                (CchInvoice::Lightning(_), CchOrderStatus::Failed) => {
                    if let Some(session) = fstore.get_payment_session(hash) {
                        ensure!(
                            session.effective_status(fstore) != PaymentStatus::Success,
                            "ConsistencyOracle: {label} failed ReceiveBTC CchOrder {hash} has SUCCEEDED Fiber payment session (uncompensated outgoing payout)"
                        );
                    }
                }
                (
                    CchInvoice::Lightning(_),
                    CchOrderStatus::Success | CchOrderStatus::OutgoingSuccess,
                ) => {
                    let session = fstore.get_payment_session(hash).ok_or_else(|| {
                        anyhow::anyhow!(
                            "ConsistencyOracle: {label} {:?} ReceiveBTC CchOrder {hash} has missing outgoing Fiber payment session",
                            order.status
                        )
                    })?;
                    ensure!(
                        session.effective_status(fstore) == PaymentStatus::Success,
                        "ConsistencyOracle: {label} {:?} ReceiveBTC CchOrder {hash} has non-Success Fiber payment session {:?}",
                        order.status,
                        session.effective_status(fstore)
                    );
                    ensure!(
                        session.payment_preimage() == order.payment_preimage,
                        "ConsistencyOracle: {label} {:?} ReceiveBTC CchOrder {hash} preimage disagrees with Fiber payment session",
                        order.status
                    );
                }
                (
                    CchInvoice::Fiber(_),
                    CchOrderStatus::Pending | CchOrderStatus::IncomingAccepted,
                ) => {
                    if let Some(inv_status) = fstore.get_invoice_status(&hash) {
                        ensure!(
                            inv_status != CkbInvoiceStatus::Paid,
                            "ConsistencyOracle: {label} {:?} SendBTC CchOrder {hash} already has PAID incoming Fiber invoice",
                            order.status
                        );
                    }
                }
                (CchInvoice::Fiber(_), CchOrderStatus::Failed) => {
                    if let Some(inv_status) = fstore.get_invoice_status(&hash) {
                        ensure!(
                            inv_status != CkbInvoiceStatus::Paid,
                            "ConsistencyOracle: {label} failed SendBTC CchOrder {hash} has PAID incoming Fiber invoice (uncompensated incoming capture)"
                        );
                    }
                }
                (CchInvoice::Lightning(_), CchOrderStatus::OutgoingInFlight) => {
                    if let Some(session) = fstore.get_payment_session(hash) {
                        ensure!(
                            session.effective_status(fstore) != PaymentStatus::Success,
                            "ConsistencyOracle: {label} OutgoingInFlight ReceiveBTC CchOrder {hash} already has SUCCEEDED Fiber payment session"
                        );
                    }
                }
                (CchInvoice::Fiber(_), CchOrderStatus::OutgoingInFlight) => {
                    if let Some(inv_status) = fstore.get_invoice_status(&hash) {
                        ensure!(
                            !matches!(
                                inv_status,
                                CkbInvoiceStatus::Paid
                                    | CkbInvoiceStatus::Cancelled
                                    | CkbInvoiceStatus::Expired
                            ),
                            "ConsistencyOracle: {label} OutgoingInFlight SendBTC CchOrder {hash} has terminal incoming Fiber invoice status {inv_status:?}"
                        );
                    }
                }
                (CchInvoice::Fiber(_), CchOrderStatus::OutgoingSuccess) => {
                    let inv_status = fstore.get_invoice_status(&hash);
                    ensure!(
                        !matches!(
                            inv_status,
                            Some(CkbInvoiceStatus::Cancelled | CkbInvoiceStatus::Expired)
                        ),
                        "ConsistencyOracle: {label} OutgoingSuccess SendBTC CchOrder {hash} has Cancelled/Expired incoming Fiber invoice ({inv_status:?}) — uncompensated outgoing BTC payout"
                    );
                }
                (CchInvoice::Fiber(_), CchOrderStatus::Success) => {
                    let inv_status = fstore.get_invoice_status(&hash);
                    ensure!(
                        inv_status == Some(CkbInvoiceStatus::Paid),
                        "ConsistencyOracle: {label} succeeded SendBTC CchOrder {hash} has non-Paid Fiber invoice status {inv_status:?}"
                    );
                    let preimage = order.payment_preimage.ok_or_else(|| {
                        anyhow::anyhow!(
                            "ConsistencyOracle: {label} succeeded SendBTC CchOrder {hash} is missing payment_preimage"
                        )
                    })?;
                    ensure!(
                        Hash256::from(HashAlgorithm::Sha256.hash(preimage)) == hash,
                        "ConsistencyOracle: {label} succeeded SendBTC CchOrder {hash} preimage hash mismatch"
                    );
                    if let Some(stored_preimage) = fstore.get_preimage(&hash) {
                        ensure!(
                            stored_preimage == preimage,
                            "ConsistencyOracle: {label} succeeded SendBTC CchOrder {hash} preimage disagrees with Fiber invoice store"
                        );
                    }
                }
            }
        }
    }
    for recv_hash in store.get_receive_btc_order_creation_keys_iter() {
        ensure!(
            store.get_send_btc_order_creation(&recv_hash).is_err(),
            "ConsistencyOracle: {label} payment_hash {recv_hash} exists in BOTH ReceiveBtc and SendBtc creation intents"
        );
    }
    Ok(())
}

fn tlc_is_fulfilled(
    store: &fnn::store::Store,
    channel_id: &Hash256,
    tlc: &fnn::fiber_types::TlcInfo,
) -> bool {
    if matches!(
        tlc.removed_reason,
        Some(fnn::fiber_types::RemoveTlcReason::RemoveTlcFulfill(_))
    ) {
        return true;
    }
    ChannelActorStateStore::get_onchain_tlc_settlement(
        store,
        channel_id,
        tlc.tlc_id,
        &tlc.payment_hash,
    )
    .is_some_and(|receipt| {
        receipt
            .preimage
            .is_some_and(|p| Hash256::from(tlc.hash_algorithm.hash(p)) == tlc.payment_hash)
    })
}

fn is_tlc_eligible_for_invoice(
    state: &ChannelActorState,
    tlc: &fnn::fiber_types::TlcInfo,
    invoice: &fnn::invoice::CkbInvoice,
) -> bool {
    tlc.applied_flags
        .contains(fnn::fiber_types::AppliedFlags::ADD)
        && state.funding_udt_type_script.as_ref() == invoice.udt_type_script()
        && tlc.hash_algorithm == invoice.hash_algorithm().copied().unwrap_or_default()
}

fn is_tlc_failed_or_queued_fail(
    state: &ChannelActorState,
    tlc: &fnn::fiber_types::TlcInfo,
) -> bool {
    matches!(
        tlc.removed_reason,
        Some(fnn::fiber_types::RemoveTlcReason::RemoveTlcFail(_))
    ) || state.retryable_tlc_operations.iter().any(|op| {
        matches!(
            op,
            fnn::fiber_types::RetryableTlcOperation::RemoveTlc(
                queued,
                fnn::fiber_types::RemoveTlcReason::RemoveTlcFail(_)
            ) if *queued == tlc.tlc_id
        )
    })
}

fn is_closed_awaiting_onchain_settlement(state: &ChannelActorState) -> bool {
    match state.state {
        ChannelState::Closed(flags) => flags.contains(CloseFlags::WAITING_ONCHAIN_SETTLEMENT),
        ChannelState::ShuttingDown(flags) => {
            flags.contains(fnn::fiber_types::ShuttingDownFlags::WAITING_COMMITMENT_CONFIRMATION)
        }
        _ => false,
    }
}

fn is_tlc_claimable_for_received_invoice(
    store: &fnn::store::Store,
    state: &ChannelActorState,
    tlc: &fnn::fiber_types::TlcInfo,
    invoice: &fnn::invoice::CkbInvoice,
    now: u64,
) -> bool {
    if tlc.forwarding_tlc.is_some()
        || state.waiting_forward_tlc_tasks.contains_key(&tlc.tlc_id)
        || is_tlc_failed_or_queued_fail(state, tlc)
        || !is_tlc_eligible_for_invoice(state, tlc, invoice)
    {
        return false;
    }
    if !state.is_closed() {
        return tlc.removed_reason.is_none() && tlc.expiry > now;
    }
    if !is_closed_awaiting_onchain_settlement(state) {
        return false;
    }
    if !matches!(
        tlc.status,
        fnn::fiber_types::TlcStatus::Inbound(
            fnn::fiber_types::InboundTlcStatus::Committed
                | fnn::fiber_types::InboundTlcStatus::LocalRemoved
        )
    ) {
        return false;
    }
    match ChannelActorStateStore::get_onchain_tlc_settlement(
        store,
        &state.get_id(),
        tlc.tlc_id,
        &tlc.payment_hash,
    ) {
        Some(receipt) => receipt
            .preimage
            .is_some_and(|p| Hash256::from(tlc.hash_algorithm.hash(p)) == tlc.payment_hash),
        None => tlc.expiry > now,
    }
}

/// Assert universal invoice-settlement and payment-atomicity invariants across every channel in `store`:
/// 1. (CH-01) No fulfilled received TLC (`RemoveTlcFulfill`) for an invoice in `store` may have
///    a mismatched `funding_udt_type_script`, mismatched `hash_algorithm`, or missing
///    `AppliedFlags::ADD`.
/// 2. (DIFF-01) No `Received` manual hold invoice (without a revealed preimage) may retain a
///    `payment_hold_tlc` row on a non-closed channel whose `tlc.expiry` has already passed.
/// 3. (MPP / Amountless Atomicity) For any invoice in `Received` (no preimage yet) or `Paid`:
///    - If `invoice.allow_mpp()`, required total uses `invoice.amount().unwrap_or(declared_total_amount)`
///      (never `0` for amountless invoices), and `total_amount` must be consistent across all
///      claimable/fulfilled TLCs (both live channels and force-closed channels awaiting on-chain
///      settlement).
///    - A partial MPP set (`sum < required_total`) must NEVER sit in `Received` or `Paid`.
/// 4. (Rollback) No `Expired` or `Cancelled` invoice may have any fulfilled received TLC (off-chain
///    or on-chain).
pub(crate) fn audit_invoice_settlement_integrity(
    store: &fnn::store::Store,
    node_pubkey: Option<fnn::fiber::Pubkey>,
    all_channels: &[fnn::fiber::channel::ChannelActorState],
    label: &str,
) -> Result<()> {
    use fnn::invoice::PreimageStore;

    let now = fnn::now_timestamp_as_millis_u64();
    let channels: BTreeMap<Hash256, &fnn::fiber::channel::ChannelActorState> = all_channels
        .iter()
        .map(|state| (state.get_id(), state))
        .collect();

    for state in all_channels {
        let channel_id = state.get_id();
        for tlc in &state.core.tlc_state.received_tlcs.tlcs {
            if !matches!(
                tlc.removed_reason,
                Some(fnn::fiber_types::RemoveTlcReason::RemoveTlcFulfill(_))
            ) {
                continue;
            }
            let Some(invoice) = store.get_invoice(&tlc.payment_hash) else {
                continue;
            };
            let expected_hash_alg = invoice.hash_algorithm().copied().unwrap_or_default();
            ensure!(
                tlc.applied_flags
                    .contains(fnn::fiber_types::AppliedFlags::ADD),
                "ConsistencyOracle: {label} channel {channel_id} fulfilled TLC {} for invoice {} without AppliedFlags::ADD",
                tlc.id(),
                tlc.payment_hash
            );
            ensure!(
                state.funding_udt_type_script.as_ref() == invoice.udt_type_script(),
                "ConsistencyOracle: {label} channel {channel_id} fulfilled TLC {} for invoice {} with mismatched asset",
                tlc.id(),
                tlc.payment_hash
            );
            ensure!(
                tlc.hash_algorithm == expected_hash_alg,
                "ConsistencyOracle: {label} channel {channel_id} fulfilled TLC {} for invoice {} with mismatched hash_algorithm ({:?} != {:?})",
                tlc.id(),
                tlc.payment_hash,
                tlc.hash_algorithm,
                expected_hash_alg
            );
        }
    }

    for (payment_hash, hold_tlcs) in store.get_node_hold_tlcs() {
        if store.get_invoice_status(&payment_hash) != Some(CkbInvoiceStatus::Received)
            || store.get_preimage(&payment_hash).is_some()
        {
            continue;
        }
        for hold in hold_tlcs {
            let Some(channel) = channels.get(&hold.channel_id) else {
                continue;
            };
            if channel.is_closed() {
                continue;
            }
            if let Some(tlc) = channel
                .tlc_state
                .get(&fnn::fiber_types::TLCId::Received(hold.tlc_id))
            {
                if tlc.removed_reason.is_none() {
                    ensure!(
                        tlc.expiry > now,
                        "ConsistencyOracle: {label} Received hold invoice {payment_hash} retains expired non-closed hold TLC {} on channel {} (expiry={} <= now={now})",
                        hold.tlc_id,
                        hold.channel_id,
                        tlc.expiry
                    );
                }
            }
        }
    }

    let node_pubkey = node_pubkey.or_else(|| all_channels.first().map(|ch| ch.get_local_pubkey()));

    for (payment_hash, status) in simulation::all_invoice_statuses(store) {
        let invoice = store.get_invoice(&payment_hash).ok_or_else(|| {
            anyhow::anyhow!(
                "ConsistencyOracle: {label} orphan invoice status {status:?} for {payment_hash} missing invoice payload"
            )
        })?;
        match status {
            CkbInvoiceStatus::Received if store.get_preimage(&payment_hash).is_none() => {
                let mut claimable: Vec<&fnn::fiber_types::TlcInfo> = Vec::new();
                for state in all_channels {
                    for tlc in &state.core.tlc_state.received_tlcs.tlcs {
                        if tlc.payment_hash == payment_hash
                            && is_tlc_claimable_for_received_invoice(
                                store, state, tlc, &invoice, now,
                            )
                        {
                            claimable.push(tlc);
                        }
                    }
                }
                ensure!(
                    !claimable.is_empty(),
                    "ConsistencyOracle: {label} Received invoice {payment_hash} (no preimage) has zero claimable TLCs across live and awaiting-settlement channels"
                );
                if invoice.allow_mpp() {
                    ensure!(
                        claimable
                            .windows(2)
                            .all(|w| w[0].total_amount == w[1].total_amount),
                        "ConsistencyOracle: {label} Received MPP invoice {payment_hash} has inconsistent total_amount across claimable TLCs: {:?}",
                        claimable
                            .iter()
                            .map(|t| (t.id(), t.amount, t.total_amount))
                            .collect::<Vec<_>>()
                    );
                    let declared_total_amount =
                        claimable[0].total_amount.unwrap_or(claimable[0].amount);
                    let required_total = invoice.amount().unwrap_or(declared_total_amount);
                    ensure!(
                        declared_total_amount >= invoice.amount().unwrap_or(0),
                        "ConsistencyOracle: {label} Received MPP invoice {payment_hash} declared_total_amount={declared_total_amount} < invoice.amount={:?}",
                        invoice.amount()
                    );
                    let claimable_sum = claimable
                        .iter()
                        .fold(0u128, |acc, tlc| acc.saturating_add(tlc.amount));
                    ensure!(
                        claimable_sum >= required_total,
                        "ConsistencyOracle: {label} Received MPP invoice {payment_hash} holds partial claimable set (sum={claimable_sum} < required={required_total}, invoice_amount={:?}, declared_total={declared_total_amount}, parts={})",
                        invoice.amount(),
                        claimable.len()
                    );
                } else {
                    let required_total = invoice.amount().unwrap_or(0);
                    ensure!(
                        claimable.iter().any(|tlc| tlc.amount >= required_total),
                        "ConsistencyOracle: {label} Received non-MPP invoice {payment_hash} has no claimable TLC meeting required_total={required_total}"
                    );
                }
            }
            CkbInvoiceStatus::Paid => {
                let expected_hash_alg = invoice.hash_algorithm().copied().unwrap_or_default();
                if let Some(preimage) = store.get_preimage(&payment_hash) {
                    ensure!(
                        Hash256::from(expected_hash_alg.hash(preimage)) == payment_hash,
                        "ConsistencyOracle: {label} Paid invoice {payment_hash} has mismatched stored preimage"
                    );
                }
                let mut fulfilled: BTreeMap<(Hash256, u64), (u128, Option<u128>)> = BTreeMap::new();
                if let Some(pubkey) = node_pubkey {
                    for entry in simulation::pruned_final_received_fulfills(pubkey, payment_hash) {
                        ensure!(
                            entry.applied_flags.contains(fnn::fiber_types::AppliedFlags::ADD),
                            "ConsistencyOracle: {label} Paid invoice {payment_hash} pruned fulfilled received TLC {} lacked AppliedFlags::ADD ({:?})",
                            entry.tlc_id,
                            entry.applied_flags
                        );
                        ensure!(
                            entry.funding_udt_type_script.as_ref() == invoice.udt_type_script(),
                            "ConsistencyOracle: {label} Paid invoice {payment_hash} pruned fulfilled received TLC {} asset mismatch",
                            entry.tlc_id
                        );
                        ensure!(
                            entry.hash_algorithm == expected_hash_alg,
                            "ConsistencyOracle: {label} Paid invoice {payment_hash} pruned fulfilled received TLC {} hash_algorithm {:?} != {:?}",
                            entry.tlc_id,
                            entry.hash_algorithm,
                            expected_hash_alg
                        );
                        ensure!(
                            Hash256::from(expected_hash_alg.hash(entry.payment_preimage))
                                == payment_hash,
                            "ConsistencyOracle: {label} Paid invoice {payment_hash} pruned fulfilled received TLC {} has mismatched preimage",
                            entry.tlc_id
                        );
                        fulfilled.insert(
                            (entry.channel, entry.tlc_id),
                            (entry.amount, entry.total_amount),
                        );
                    }
                }
                for state in all_channels {
                    let channel_id = state.get_id();
                    for tlc in &state.core.tlc_state.received_tlcs.tlcs {
                        if tlc.payment_hash == payment_hash
                            && tlc.forwarding_tlc.is_none()
                            && !state.waiting_forward_tlc_tasks.contains_key(&tlc.tlc_id)
                            && tlc_is_fulfilled(store, &channel_id, tlc)
                        {
                            ensure!(
                                is_tlc_eligible_for_invoice(state, tlc, &invoice),
                                "ConsistencyOracle: {label} Paid invoice {payment_hash} fulfilled received TLC {} failed CH-01 eligibility (flags={:?}, hash_alg={:?})",
                                tlc.id(),
                                tlc.applied_flags,
                                tlc.hash_algorithm
                            );
                            if let Some(fnn::fiber_types::RemoveTlcReason::RemoveTlcFulfill(
                                fulfill,
                            )) = &tlc.removed_reason
                            {
                                ensure!(
                                    Hash256::from(expected_hash_alg.hash(fulfill.payment_preimage))
                                        == payment_hash,
                                    "ConsistencyOracle: {label} Paid invoice {payment_hash} fulfilled received TLC {} has mismatched preimage",
                                    tlc.id()
                                );
                            }
                            fulfilled.insert((channel_id, tlc.id()), (tlc.amount, tlc.total_amount));
                        }
                    }
                }
                let fulfilled_vals: Vec<(u128, Option<u128>)> =
                    fulfilled.values().copied().collect();
                if invoice.allow_mpp() && fulfilled_vals.len() > 1 {
                    ensure!(
                        fulfilled_vals.windows(2).all(|w| w[0].1 == w[1].1),
                        "ConsistencyOracle: {label} Paid MPP invoice {payment_hash} has inconsistent total_amount across fulfilled TLCs: {:?}",
                        fulfilled
                    );
                }
                ensure!(
                    !fulfilled_vals.is_empty(),
                    "ConsistencyOracle: {label} Paid invoice {payment_hash} has zero fulfilled received TLCs (live + pruned)"
                );
                let fulfilled_sum = fulfilled_vals
                    .iter()
                    .fold(0u128, |acc, (amount, _)| acc.saturating_add(*amount));
                if invoice.allow_mpp() {
                    let declared_total_amount = fulfilled_vals[0].1.unwrap_or(fulfilled_vals[0].0);
                    ensure!(
                        declared_total_amount >= invoice.amount().unwrap_or(0),
                        "ConsistencyOracle: {label} Paid MPP invoice {payment_hash} declared_total_amount={declared_total_amount} < invoice.amount={:?}",
                        invoice.amount()
                    );
                    if invoice.amount().is_none() {
                        ensure!(
                            declared_total_amount > 0,
                            "ConsistencyOracle: {label} Paid amountless MPP invoice {payment_hash} has zero declared_total_amount"
                        );
                    }
                    let required_total = invoice.amount().unwrap_or(declared_total_amount);
                    ensure!(
                        fulfilled_sum >= required_total,
                        "ConsistencyOracle: {label} Paid MPP invoice {payment_hash} settled partial TLC set (sum={fulfilled_sum} < required={required_total}, invoice_amount={:?}, declared_total={declared_total_amount}, parts={})",
                        invoice.amount(),
                        fulfilled_vals.len()
                    );
                    let min_part = fulfilled_vals
                        .iter()
                        .map(|(amount, _)| *amount)
                        .min()
                        .unwrap_or(0);
                    ensure!(
                        fulfilled_sum.saturating_sub(min_part) < required_total,
                        "ConsistencyOracle: {label} Paid MPP invoice {payment_hash} settled redundant overpaid shard(s) (sum={fulfilled_sum}, min_part={min_part}, required={required_total}, parts={})",
                        fulfilled_vals.len()
                    );
                } else {
                    let required_total = invoice.amount().unwrap_or(0);
                    ensure!(
                        fulfilled_vals.len() == 1 && fulfilled_sum > 0 && fulfilled_sum >= required_total,
                        "ConsistencyOracle: {label} Paid non-MPP invoice {payment_hash} settled invalid TLC set (parts={}, sum={fulfilled_sum}, required={required_total})",
                        fulfilled_vals.len()
                    );
                }
            }
            CkbInvoiceStatus::Open | CkbInvoiceStatus::Expired | CkbInvoiceStatus::Cancelled => {
                if let Some(pubkey) = node_pubkey {
                    let pruned = simulation::pruned_final_received_fulfills(pubkey, payment_hash);
                    if let Some(entry) = pruned.first() {
                        bail!(
                            "ConsistencyOracle: {label} {status:?} invoice {payment_hash} has pruned fulfilled received TLC {} on channel {} (amount={}) — rollback violated",
                            entry.tlc_id,
                            entry.channel,
                            entry.amount
                        );
                    }
                }
                for state in all_channels {
                    let channel_id = state.get_id();
                    for tlc in &state.core.tlc_state.received_tlcs.tlcs {
                        if tlc.payment_hash == payment_hash
                            && tlc.forwarding_tlc.is_none()
                            && !state.waiting_forward_tlc_tasks.contains_key(&tlc.tlc_id)
                            && tlc_is_fulfilled(store, &channel_id, tlc)
                        {
                            bail!(
                                "ConsistencyOracle: {label} {status:?} invoice {payment_hash} has fulfilled received TLC {} on channel {channel_id} (amount={}) — rollback violated",
                                tlc.id(),
                                tlc.amount
                            );
                        }
                    }
                }
            }
            CkbInvoiceStatus::Received => {
                // Preimage-bearing `Received` invoice (transient state between receive and
                // immediate/settled `Paid`): must still have at least one non-failed received TLC
                // or pruned fulfill (never silently abandoned with zero backing TLCs).
                let has_live_backing = all_channels.iter().any(|state| {
                    state.core.tlc_state.received_tlcs.tlcs.iter().any(|tlc| {
                        tlc.payment_hash == payment_hash
                            && tlc.forwarding_tlc.is_none()
                            && !is_tlc_failed_or_queued_fail(state, tlc)
                    })
                });
                let has_pruned_backing = node_pubkey.is_some_and(|pk| {
                    !simulation::pruned_final_received_fulfills(pk, payment_hash).is_empty()
                });
                ensure!(
                    has_live_backing || has_pruned_backing,
                    "ConsistencyOracle: {label} preimage-bearing Received invoice {payment_hash} has zero live or pruned backing received TLCs"
                );
            }
        }
    }

    Ok(())
}

/// Assert that every persisted `payment_hold_tlc` row still corresponds to an active,
/// unremoved received TLC in durable channel state.
pub(crate) fn audit_no_orphan_hold_tlcs(
    store: &fnn::store::Store,
    all_channels: &[fnn::fiber::channel::ChannelActorState],
    label: &str,
) -> Result<()> {
    let channels: BTreeMap<Hash256, &fnn::fiber::channel::ChannelActorState> = all_channels
        .iter()
        .map(|state| (state.get_id(), state))
        .collect();
    for (payment_hash, hold_tlcs) in store.get_node_hold_tlcs() {
        let invoice_exists = store.get_invoice_status(&payment_hash).is_some();
        for hold in hold_tlcs {
            ensure!(
                invoice_exists,
                "StorageIntegrityOracle: {label} orphan payment_hold_tlc for nonexistent invoice {payment_hash} on channel {} tlc_id={}",
                hold.channel_id,
                hold.tlc_id
            );
            let Some(channel) = channels.get(&hold.channel_id) else {
                bail!(
                    "StorageIntegrityOracle: {label} orphan payment_hold_tlc for payment {payment_hash} referencing missing channel {}",
                    hold.channel_id
                );
            };
            let finalized_closed = channel.is_closed() && !channel.is_waiting_onchain_settlement();
            let tlc = channel
                .tlc_state
                .get(&fnn::fiber_types::TLCId::Received(hold.tlc_id));
            let stale = finalized_closed
                || match tlc {
                    None => true,
                    Some(info) => {
                        info.removed_reason.is_some()
                            && (info
                                .applied_flags
                                .contains(fnn::fiber_types::AppliedFlags::REMOVE)
                                || channel.is_closed())
                    }
                };
            ensure!(
                !stale,
                "StorageIntegrityOracle: {label} orphan payment_hold_tlc for payment {payment_hash} on channel {} tlc_id={} (closed={}, tlc_present={}, removed_reason={:?})",
                hold.channel_id,
                hold.tlc_id,
                channel.is_closed(),
                tlc.is_some(),
                tlc.and_then(|t| t.removed_reason.as_ref()),
            );
        }
    }
    Ok(())
}

/// Global observer oracle asserting that `NetworkServiceEvent::ChannelClosed` is published at most
/// once per `(channel_id, tx_hash)` on each node.
pub(crate) struct ChannelCloseNotificationOracle;

impl ChannelCloseNotificationOracle {
    pub(crate) fn audit(harness: &Harness) -> Result<()> {
        let slots = harness.nodes.borrow();
        for (node, slot) in slots.iter().enumerate().take(harness.peers.len()) {
            let mut seen: BTreeMap<(Hash256, Hash256), usize> = BTreeMap::new();
            for &(channel_id, tx_hash) in &slot.closed_events {
                let count = seen.entry((channel_id, tx_hash)).or_insert(0);
                *count += 1;
                ensure!(
                    *count <= 1,
                    "ChannelCloseNotificationOracle: node {} published duplicate NetworkServiceEvent::ChannelClosed for channel {channel_id} tx {tx_hash} (count={count})",
                    NAMES[node],
                );
            }
        }
        Ok(())
    }
}

/// Global oracle verifying channel opening record durability & watchtower cleanup invariants:
/// 1. A channel in `Closed(ABANDONED | FUNDING_ABORTED)` must not leave its opening record stuck
///    in `WaitingForPeer`.
/// 2. An expired inbound manual-accept opening record (`is_acceptor && WaitingForPeer`) must not
///    linger in durable storage past its funding/accept deadline.
/// 3. A failed/aborted/abandoned channel whose actor state was deleted must not leave a leaked
///    watch entry consuming watchtower quota.
pub(crate) struct OpeningRecordOracle;

fn audit_opening_records_for_scope(
    scope: &str,
    store: &fnn::store::Store,
    wt_channels: &BTreeSet<Hash256>,
    enforce_removals: bool,
    now_ms: u64,
    expiry_ms: u64,
) -> Result<()> {
    use fnn::fiber::channel::{ChannelActorStateStore, ChannelOpenRecordStore};
    use fnn::fiber_types::{ChannelOpeningStatus, ChannelState};

    for record in store.get_channel_open_records() {
        let actor_state = store.get_channel_actor_state(&record.channel_id);
        let is_non_terminal_opening = matches!(
            record.status,
            ChannelOpeningStatus::WaitingForPeer
                | ChannelOpeningStatus::FundingTxBuilding
                | ChannelOpeningStatus::FundingTxBroadcasted
        );
        if let Some(state) = actor_state.as_ref() {
            if state.state == ChannelState::ChannelReady
                && record.status != ChannelOpeningStatus::ChannelReady
            {
                bail!(
                    "OpeningRecordOracle: {scope} channel {} is ChannelReady yet opening record is {:?}",
                    record.channel_id,
                    record.status
                );
            }
            if state.is_closed() && is_non_terminal_opening {
                bail!(
                    "OpeningRecordOracle: {scope} channel {} is {:?} yet opening record is stuck in {:?}",
                    record.channel_id,
                    state.state,
                    record.status
                );
            }
        } else if matches!(
            record.status,
            ChannelOpeningStatus::FundingTxBuilding | ChannelOpeningStatus::FundingTxBroadcasted
        ) {
            bail!(
                "OpeningRecordOracle: {scope} orphan intermediate opening record {} ({:?}) with no channel actor state",
                record.channel_id,
                record.status
            );
        } else if record.status == ChannelOpeningStatus::WaitingForPeer
            && now_ms.saturating_sub(record.created_at) > expiry_ms
        {
            bail!(
                "OpeningRecordOracle: {scope} expired opening record {} (is_acceptor={}) lingered in WaitingForPeer (age={}ms > {}ms)",
                record.channel_id,
                record.is_acceptor,
                now_ms.saturating_sub(record.created_at),
                expiry_ms
            );
        }
        if enforce_removals
            && record.status == ChannelOpeningStatus::Failed
            && actor_state.is_none()
            && wt_channels.contains(&record.channel_id)
        {
            bail!(
                "OpeningRecordOracle: {scope} aborted/abandoned channel {} leaked watch in watchtower store",
                record.channel_id
            );
        }
    }
    Ok(())
}

impl OpeningRecordOracle {
    pub(crate) fn audit(harness: &Harness) -> Result<()> {
        use fnn::lsp::TenantRegistryStore;
        use fnn::watchtower::WatchtowerStore;

        let now_ms = fnn::now_timestamp_as_millis_u64();
        let expiry_ms = fnn::fiber::config::DEFAULT_FUNDING_TIMEOUT_SECONDS * 1_000;
        let shared_external = harness.watchtowers.as_ref().is_some_and(|towers| {
            harness.watchtower_disks.len() == 1
                && towers.len() > 1
                && towers[0].mode == crate::tower::TowerMode::External
        });
        let slots = harness.nodes.borrow();
        for (node, slot) in slots.iter().enumerate().take(harness.peers.len()) {
            if slot.storage_failed || harness.disks[node].fatal_hit().is_some() {
                continue;
            }
            let Some(live) = slot.node.as_ref() else {
                continue;
            };
            let owner_node_id = if shared_external {
                NodeId::from_bytes(vec![node as u8 + 1])
            } else {
                NodeId::local()
            };
            let wt_channels: BTreeSet<Hash256> = harness
                .watchtowers
                .as_ref()
                .and_then(|towers| {
                    if shared_external {
                        towers.first()
                    } else {
                        towers.get(node)
                    }
                })
                .and_then(|tower| tower.store.borrow().clone())
                .map(|store| {
                    store
                        .get_watch_channels_with_nodes()
                        .into_iter()
                        .filter(|(owner, _)| *owner == owner_node_id)
                        .map(|(_, item)| item.channel_id)
                        .collect()
                })
                .unwrap_or_default();

            let enforce_removals = harness
                .watchtowers
                .as_ref()
                .and_then(|towers| towers.get(node))
                .is_none_or(|tower| {
                    tower.mode == crate::tower::TowerMode::BuiltIn
                        || tower.rpc.dropped_remove_watch_channel() == 0
                });
            audit_opening_records_for_scope(
                &format!("node {}", NAMES[node]),
                &live.store,
                &wt_channels,
                enforce_removals,
                now_ms,
                expiry_ms,
            )?;

            if harness.lsp_node == Some(node) {
                let lsp_meta = live.store.namespaced(NodeNamespace::lsp_metadata());
                let hosted_watched = live.store.get_watch_channels_with_nodes();
                if let Ok(tenants) = lsp_meta.list_tenants() {
                    for tenant in tenants {
                        let tenant_node_id =
                            fnn::lsp::tenant_watchtower_node_id(&tenant.tenant_pubkey);
                        let tenant_wt_channels: BTreeSet<Hash256> = hosted_watched
                            .iter()
                            .filter(|(owner, _)| *owner == tenant_node_id)
                            .map(|(_, item)| item.channel_id)
                            .collect();
                        let tenant_store = live
                            .store
                            .namespaced(NodeNamespace::hosted_tenant(tenant.tenant_id.as_str()));
                        audit_opening_records_for_scope(
                            &format!("hosted tenant {}", tenant.tenant_id),
                            &tenant_store,
                            &tenant_wt_channels,
                            true,
                            now_ms,
                            expiry_ms,
                        )?;
                    }
                }
            }
        }
        Ok(())
    }
}

/// Global oracle verifying that surviving `payment_hold_tlc` rows preserve their original
/// `hold_expire_at` across node crashes and restarts (instead of shrinking to a default timer).
pub(crate) struct HoldDeadlinePreservationOracle;

impl HoldDeadlinePreservationOracle {
    pub(crate) fn audit(harness: &Harness) -> Result<()> {
        use fnn::fiber::channel::ChannelActorStateStore;

        let mut recorded = harness.recorded_hold_deadlines.borrow_mut();
        if recorded.is_empty() {
            return Ok(());
        }
        let nodes_with_records: BTreeSet<usize> = recorded.keys().map(|(n, ..)| *n).collect();
        let slots = harness.nodes.borrow();
        let mut watermarks = harness.hold_deadline_audit_watermarks.borrow_mut();
        let mut to_prune = Vec::new();
        for node in nodes_with_records {
            if node >= harness.peers.len() {
                continue;
            }
            let slot = &slots[node];
            if slot.storage_failed || harness.disks[node].fatal_hit().is_some() {
                continue;
            }
            let Some(live) = slot.node.as_ref() else {
                continue;
            };
            let current_mark = (slot.generation, harness.disks[node].hold_table_version());
            if watermarks.get(&node) == Some(&current_mark) {
                continue;
            }
            let mut present_keys: BTreeSet<(usize, Hash256, Hash256, u64)> = BTreeSet::new();
            let mut check_store = |scope: &str, store: &Store| -> Result<()> {
                for (payment_hash, hold_tlcs) in store.get_node_hold_tlcs() {
                    for hold in hold_tlcs {
                        let key = (node, payment_hash, hold.channel_id, hold.tlc_id);
                        present_keys.insert(key);
                        if let Some(&orig_deadline) = recorded.get(&key) {
                            ensure!(
                                hold.hold_expire_at == orig_deadline,
                                "HoldDeadlinePreservationOracle: {scope} hold TLC (payment={}, ch={}, tlc={}) deadline changed across restart: original={} current={}",
                                payment_hash,
                                hold.channel_id,
                                hold.tlc_id,
                                orig_deadline,
                                hold.hold_expire_at
                            );
                        }
                    }
                }
                Ok(())
            };
            check_store(NAMES[node], &live.store)?;
            if harness.lsp_node == Some(node) {
                for ns in live.store.hosted_tenant_namespaces() {
                    let tstore = live.store.namespaced(ns.clone());
                    check_store(&format!("{} tenant:{ns:?}", NAMES[node]), &tstore)?;
                }
            }
            for &key in recorded.keys() {
                if key.0 == node && !present_keys.contains(&key) {
                    to_prune.push(key);
                }
            }
            watermarks.insert(node, current_mark);
        }
        for key in to_prune {
            recorded.remove(&key);
        }
        Ok(())
    }
}

fn check_sqlite_integrity(db_path: &std::path::Path, label: &str, full_check: bool) -> Result<()> {
    if !crate::sqlite_vfs::db_exists(db_path) {
        return Ok(());
    }
    let conn = crate::sqlite_vfs::open_readonly_connection(db_path).with_context(|| {
        format!(
            "StorageIntegrityOracle: open {} ({})",
            label,
            db_path.display()
        )
    })?;
    let pragma = if full_check {
        "PRAGMA integrity_check"
    } else {
        "PRAGMA quick_check"
    };
    let integrity: String = conn
        .query_row(pragma, [], |row| row.get(0))
        .with_context(|| format!("StorageIntegrityOracle: {pragma} on {label}"))?;
    ensure!(
        integrity == "ok",
        "StorageIntegrityOracle: {pragma} failed on {label}: {integrity}"
    );
    let mut fk_stmt = conn
        .prepare("PRAGMA foreign_key_check")
        .with_context(|| format!("StorageIntegrityOracle: PRAGMA foreign_key_check on {label}"))?;
    let fk_rows = fk_stmt.query_map([], |_row| Ok(()))?.count();
    ensure!(
        fk_rows == 0,
        "StorageIntegrityOracle: PRAGMA foreign_key_check found {fk_rows} violation(s) on {label}"
    );
    Ok(())
}

/// Universal storage-integrity oracle executed at the end of every DST run:
/// runs full SQLite `PRAGMA integrity_check` on any DB whose `SimulatedDisk` experienced a disk
/// fault, and `PRAGMA quick_check` + `PRAGMA foreign_key_check` on fault-free DBs, audits
/// cache-vs-disk & secondary index parity across public/tenant/LSP namespaces, and verifies
/// failed-payment preimage hygiene.
pub(crate) struct StorageIntegrityOracle;

impl StorageIntegrityOracle {
    pub(crate) fn audit(harness: &Harness) -> Result<()> {
        use fnn::lsp::TenantRegistryStore;

        for (node, name) in NAMES.iter().enumerate().take(harness.peers.len()) {
            let db_path = harness.storage_root.join(name).join("data.sqlite");
            let full_check = harness
                .disks
                .get(node)
                .is_some_and(|disk| disk.total_fault_hits() > 0);
            check_sqlite_integrity(&db_path, &format!("node {name}"), full_check)?;
            if harness.node_available(node) {
                let store = harness.store(node)?;
                audit_store_scope(&store, Some(harness.peers[node]), &format!("node {name}"))?;
            }
        }
        if let Some(towers) = &harness.watchtowers {
            for (idx, tower) in towers.iter().enumerate().take(harness.peers.len()) {
                let db_path = harness.storage_root.join(tower.name()).join("data.sqlite");
                let full_check = harness
                    .watchtower_disks
                    .get(idx)
                    .or_else(|| {
                        (harness.watchtower_disks.len() == 1).then(|| &harness.watchtower_disks[0])
                    })
                    .is_some_and(|disk| disk.total_fault_hits() > 0);
                check_sqlite_integrity(
                    &db_path,
                    &format!("watchtower {}", tower.name()),
                    full_check,
                )?;
                if let Some(tstore) = tower.store.borrow().clone() {
                    simulation::verify_all_store_invariants(&tstore).map_err(|err| {
                        anyhow::anyhow!(
                            "StorageIntegrityOracle: external watchtower {} store invariants: {err}",
                            tower.name()
                        )
                    })?;
                }
            }
        }
        if let Some(lsp_node) = harness.lsp_node {
            if harness.node_available(lsp_node) {
                let store = harness.store(lsp_node)?;
                let lsp_meta = store.namespaced(NodeNamespace::lsp_metadata());
                let tenants = lsp_meta.list_tenants().map_err(|err| {
                    anyhow::anyhow!("StorageIntegrityOracle: list_tenants: {err}")
                })?;
                let tenant_pubkeys: Vec<(NodeNamespace, fnn::fiber::Pubkey)> = tenants
                    .iter()
                    .map(|t| {
                        (
                            NodeNamespace::hosted_tenant(t.tenant_id.as_str()),
                            t.tenant_pubkey,
                        )
                    })
                    .collect();
                let lsp_pubkey = harness.peers[lsp_node];
                let mut seen_tenant_channels: BTreeMap<Hash256, NodeNamespace> = BTreeMap::new();
                let mut seen_tenant_outpoints: BTreeMap<ckb_types::packed::OutPoint, NodeNamespace> =
                    BTreeMap::new();
                for ns in store.hosted_tenant_namespaces() {
                    let tenant_store = store.namespaced(ns.clone());
                    let pk = tenant_pubkeys
                        .iter()
                        .find(|(k, _)| *k == ns)
                        .map(|(_, pk)| *pk);
                    let tenant_pk = pk.ok_or_else(|| {
                        anyhow::anyhow!(
                            "StorageIntegrityOracle: orphan hosted tenant namespace {ns:?} has no registered tenant in lsp_metadata"
                        )
                    })?;
                    for ch in tenant_store.get_all_channel_states() {
                        ensure!(
                            ch.get_local_pubkey() == tenant_pk,
                            "StorageIntegrityOracle: hosted tenant {ns:?} channel {} has local_pubkey {:?} != tenant_pubkey {:?}",
                            ch.get_id(),
                            ch.get_local_pubkey(),
                            tenant_pk
                        );
                        ensure!(
                            ch.get_remote_pubkey() == lsp_pubkey,
                            "StorageIntegrityOracle: hosted tenant {ns:?} channel {} has remote_pubkey {:?} != lsp_pubkey {:?}",
                            ch.get_id(),
                            ch.get_remote_pubkey(),
                            lsp_pubkey
                        );
                        if let Some(prev_ns) = seen_tenant_channels.insert(ch.get_id(), ns.clone())
                        {
                            bail!(
                                "StorageIntegrityOracle: cross-tenant channel_id {} collision between {prev_ns:?} and {ns:?}",
                                ch.get_id()
                            );
                        }
                        if let Some(op) = ch.get_funding_transaction_outpoint() {
                            if let Some(prev_ns) =
                                seen_tenant_outpoints.insert(op.clone(), ns.clone())
                            {
                                bail!(
                                    "StorageIntegrityOracle: cross-tenant funding_outpoint {op} collision between {prev_ns:?} and {ns:?}"
                                );
                            }
                        }
                    }
                    audit_store_scope(&tenant_store, Some(tenant_pk), &format!("tenant {ns:?}"))?;
                }
                for tenant in &tenants {
                    let fetched = lsp_meta.get_tenant(&tenant.tenant_id).map_err(|err| {
                        anyhow::anyhow!("StorageIntegrityOracle: get_tenant: {err}")
                    })?;
                    ensure!(
                        fetched.is_some(),
                        "StorageIntegrityOracle: tenant {} listed but missing via get_tenant",
                        tenant.tenant_id
                    );
                    let by_pubkey = lsp_meta
                        .tenant_id_by_tenant_pubkey(&tenant.tenant_pubkey)
                        .map_err(|err| {
                            anyhow::anyhow!(
                                "StorageIntegrityOracle: tenant_id_by_tenant_pubkey: {err}"
                            )
                        })?;
                    ensure!(
                        by_pubkey.as_ref() == Some(&tenant.tenant_id),
                        "StorageIntegrityOracle: tenant pubkey index mismatch for {}: got {by_pubkey:?}",
                        tenant.tenant_id
                    );
                    if let Some(root_pk) = tenant.root_signer_pubkey.as_ref() {
                        let by_root =
                            lsp_meta
                                .tenant_id_by_root_signer_pubkey(root_pk)
                                .map_err(|err| {
                                    anyhow::anyhow!(
                                    "StorageIntegrityOracle: tenant_id_by_root_signer_pubkey: {err}"
                                )
                                })?;
                        ensure!(
                            by_root.as_ref() == Some(&tenant.tenant_id),
                            "StorageIntegrityOracle: root signer index mismatch for {}: got {by_root:?}",
                            tenant.tenant_id
                        );
                    }
                }
                let pending = lsp_meta
                    .list_pending_lsp_payment_deliveries()
                    .map_err(|err| {
                        anyhow::anyhow!(
                            "StorageIntegrityOracle: list_pending_lsp_payment_deliveries: {err}"
                        )
                    })?;
                for delivery in pending {
                    let by_hash = lsp_meta
                        .list_lsp_payment_deliveries_by_payment_hash(&delivery.payment_hash)
                        .map_err(|err| {
                            anyhow::anyhow!(
                                "StorageIntegrityOracle: list_lsp_payment_deliveries_by_payment_hash: {err}"
                            )
                        })?;
                    ensure!(
                        by_hash.iter().any(|d| {
                            d.payment_hash == delivery.payment_hash
                                && d.tenant_id == delivery.tenant_id
                                && d.private_channel_id == delivery.private_channel_id
                        }),
                        "StorageIntegrityOracle: pending delivery {} for tenant {} missing from payment_hash index",
                        delivery.payment_hash,
                        delivery.tenant_id
                    );
                }
                // Every current LSP tenant channel must retain its SDK signer binding. The
                // converse is intentionally false: SDK bindings are a durable signer/key
                // directory and can outlive an unfunded opening that the LSP timed out and
                // removed from its current channel inventory.
                for (idx, wallet) in harness.wallets.borrow().iter().enumerate() {
                    if !wallet.online {
                        continue;
                    }
                    let Some(tenant_id) = wallet.tenant_id.as_ref() else {
                        continue;
                    };
                    let tenant_store =
                        store.namespaced(NodeNamespace::hosted_tenant(tenant_id.as_str()));
                    for channel in tenant_store.get_all_channel_states() {
                        ensure!(
                            wallet.bound_channels.contains(&channel.id),
                            "StorageIntegrityOracle: LSP tenant channel {} missing from SDK-{idx} signer bindings ({tenant_id})",
                            channel.id
                        );
                    }
                }
            }
        }
        // Committed funding inputs intentionally remain in `LiveCellsExclusionMap` /
        // `held_cells` for `KEEP_BLOCK_PERIOD` blocks until the next `Fund` truncates them,
        // so only LIVE (unspent) wallet cells still held at quiescence represent a real leak.
        let leaked_live_held: Vec<_> = simulation::held_funding_cell_outpoints()
            .into_iter()
            .filter(|outpoint| harness.chain.live_cell(outpoint).is_some())
            .collect();
        ensure!(
            leaked_live_held.is_empty(),
            "StorageIntegrityOracle: {} live unspent funding cell(s) remained leaked in held_cells at quiescence: {:?}",
            leaked_live_held.len(),
            leaked_live_held,
        );
        Ok(())
    }
}

/// Hosted LSP channel conservation & TLC fulfillment symmetry oracle.
/// Audits drained `simulation::take_tlc_settlements()` (zero duplicate fulfillments, mandatory
/// 1-to-1 offered/received pairing on live channels, matching amounts & payment hashes) and
/// verifies LSP <-> hosted tenant state, balance, `next_tlc_id`, TLC drain, and commitment-number
/// mirror symmetry.
pub(crate) struct HostedChannelConservationOracle;

impl HostedChannelConservationOracle {
    pub(crate) fn audit(
        harness: &Harness,
        settlements: &[simulation::TlcSettlement],
        coverage: &CoverageTracker,
    ) -> Result<()> {
        let mut offered: BTreeMap<(Hash256, fnn::fiber::types::Pubkey, u64), (Hash256, u128)> =
            BTreeMap::new();
        let mut received: BTreeMap<(Hash256, fnn::fiber::types::Pubkey, u64), (Hash256, u128)> =
            BTreeMap::new();
        for s in settlements {
            let key = (s.channel, s.node, s.id);
            let inserted = if s.offered {
                offered.insert(key, (s.payment, s.amount)).is_none()
            } else {
                received.insert(key, (s.payment, s.amount)).is_none()
            };
            if !inserted {
                coverage.record_never_violation("never:double_settlement");
                bail!(
                    "HostedChannelConservationOracle: duplicate TLC fulfillment on channel={} node={:?} offered={} tlc_id={} payment={}",
                    s.channel,
                    s.node,
                    s.offered,
                    s.id,
                    s.payment
                );
            }
        }

        // Collect channels currently ChannelReady on both endpoints (where every off-chain
        // fulfillment MUST have an exact 1-to-1 offered <-> received mirror).
        let mut live_channels: BTreeSet<Hash256> = BTreeSet::new();
        if let Some(lsp_node) = harness.lsp_node {
            if harness.node_available(lsp_node) {
                let lsp_store = harness.store(lsp_node)?;
                for ns in lsp_store.hosted_tenant_namespaces() {
                    let tenant_store = lsp_store.namespaced(ns.clone());
                    for tenant_ch in tenant_store.get_all_channel_states() {
                        let channel_id = tenant_ch.get_id();
                        let lsp_ch = lsp_store.get_channel_actor_state(&channel_id);
                        if tenant_ch.state == ChannelState::ChannelReady
                            && lsp_ch
                                .as_ref()
                                .is_some_and(|c| c.state == ChannelState::ChannelReady)
                        {
                            live_channels.insert(channel_id);
                        }
                    }
                }
            }
        }
        for (&(channel, offerer, id), &(payment, amount)) in &offered {
            let mut matched = 0usize;
            for (&(r_channel, receiver, r_id), &(r_payment, r_amount)) in &received {
                if r_channel == channel && r_id == id && receiver != offerer {
                    matched += 1;
                    if r_payment != payment || r_amount != amount {
                        coverage.record_never_violation("never:balance_conservation_violation");
                        bail!(
                            "HostedChannelConservationOracle: offered/received mismatch on channel={channel} tlc_id={id}: ({payment},{amount}) vs ({r_payment},{r_amount})"
                        );
                    }
                }
            }
            if matched > 1 || (live_channels.contains(&channel) && matched != 1) {
                coverage.record_never_violation("never:balance_conservation_violation");
                bail!(
                    "HostedChannelConservationOracle: offered TLC unmatched/duplicated (matched={matched}) on channel={channel} offerer={offerer:?} tlc_id={id} live={}",
                    live_channels.contains(&channel)
                );
            }
        }
        for (&(channel, receiver, id), &(payment, amount)) in &received {
            if !live_channels.contains(&channel) {
                continue;
            }
            let matched = offered
                .iter()
                .filter(|(&(o_ch, offerer, o_id), &(o_pay, o_amt))| {
                    o_ch == channel
                        && o_id == id
                        && offerer != receiver
                        && o_pay == payment
                        && o_amt == amount
                })
                .count();
            if matched != 1 {
                coverage.record_never_violation("never:balance_conservation_violation");
                bail!(
                    "HostedChannelConservationOracle: received TLC unmatched/duplicated (matched={matched}) on live channel={channel} receiver={receiver:?} tlc_id={id}"
                );
            }
        }

        Self::audit_hosted_state(harness, &received, coverage)
    }

    /// Universal end-of-scenario hosted channel & LSP delivery conservation audit (mounted in
    /// `scenario.rs` for every scenario with an LSP node, without requiring settlement capture).
    pub(crate) fn audit_universal(harness: &Harness, coverage: &CoverageTracker) -> Result<()> {
        let empty = BTreeMap::new();
        Self::audit_hosted_state(harness, &empty, coverage)
    }

    fn audit_hosted_state(
        harness: &Harness,
        received: &BTreeMap<(Hash256, fnn::fiber::types::Pubkey, u64), (Hash256, u128)>,
        coverage: &CoverageTracker,
    ) -> Result<()> {
        let Some(lsp_node) = harness.lsp_node else {
            return Ok(());
        };
        if !harness.node_available(lsp_node) {
            return Ok(());
        }
        let lsp_store = harness.store(lsp_node)?;
        let mut tenant_channel_ids: BTreeSet<Hash256> = BTreeSet::new();
        for ns in lsp_store.hosted_tenant_namespaces() {
            let tenant_store = lsp_store.namespaced(ns.clone());
            for tenant_ch in tenant_store.get_all_channel_states() {
                let channel_id = tenant_ch.get_id();
                tenant_channel_ids.insert(channel_id);
                let Some(lsp_ch) = lsp_store.get_channel_actor_state(&channel_id) else {
                    if tenant_ch.state == ChannelState::ChannelReady {
                        coverage.record_never_violation("never:balance_conservation_violation");
                        bail!(
                            "HostedChannelConservationOracle: hosted ChannelReady channel {channel_id} in {ns:?} missing on LSP node"
                        );
                    }
                    continue;
                };
                if (tenant_ch.state == ChannelState::ChannelReady)
                    != (lsp_ch.state == ChannelState::ChannelReady)
                {
                    coverage.record_never_violation("never:balance_conservation_violation");
                    bail!(
                        "HostedChannelConservationOracle: split-brain channel state on {channel_id} ({ns:?}): lsp={:?} vs tenant={:?}",
                        lsp_ch.state,
                        tenant_ch.state
                    );
                }
                if tenant_ch.state != ChannelState::ChannelReady {
                    continue;
                }
                if lsp_ch.get_local_balance() != tenant_ch.get_remote_balance()
                    || lsp_ch.get_remote_balance() != tenant_ch.get_local_balance()
                {
                    coverage.record_never_violation("never:balance_conservation_violation");
                    bail!(
                        "HostedChannelConservationOracle: balance asymmetry on hosted channel {channel_id} ({ns:?}): lsp=[{},{}] tenant=[{},{}]",
                        lsp_ch.get_local_balance(),
                        lsp_ch.get_remote_balance(),
                        tenant_ch.get_local_balance(),
                        tenant_ch.get_remote_balance(),
                    );
                }
                let lsp_cn = lsp_ch.get_current_commitment_numbers();
                let tenant_cn = tenant_ch.get_current_commitment_numbers();
                if lsp_cn.local != tenant_cn.remote || lsp_cn.remote != tenant_cn.local {
                    coverage.record_never_violation("never:balance_conservation_violation");
                    bail!(
                        "HostedChannelConservationOracle: commitment number asymmetry on hosted channel {channel_id} ({ns:?}): lsp={lsp_cn:?} tenant={tenant_cn:?}",
                    );
                }
                if lsp_ch.tlc_state.offered_tlcs.next_tlc_id
                    != tenant_ch.tlc_state.received_tlcs.next_tlc_id
                    || lsp_ch.tlc_state.received_tlcs.next_tlc_id
                        != tenant_ch.tlc_state.offered_tlcs.next_tlc_id
                {
                    coverage.record_never_violation("never:balance_conservation_violation");
                    bail!(
                        "HostedChannelConservationOracle: next_tlc_id asymmetry on hosted channel {channel_id} ({ns:?}): lsp=({},{}) tenant=({},{})",
                        lsp_ch.tlc_state.offered_tlcs.next_tlc_id,
                        lsp_ch.tlc_state.received_tlcs.next_tlc_id,
                        tenant_ch.tlc_state.offered_tlcs.next_tlc_id,
                        tenant_ch.tlc_state.received_tlcs.next_tlc_id,
                    );
                }
                ensure!(
                    !lsp_ch.any_tlc_pending() && !tenant_ch.any_tlc_pending(),
                    "HostedChannelConservationOracle: hosted channel {channel_id} ({ns:?}) still has pending TLCs after drain"
                );
            }
        }

        // Cross-channel hosted delivery net conservation on Public T (LSP host):
        // every finalized LspPaymentDelivery must agree with both Public T's downstream payment
        // session and the upstream TLC outcome (no uncompensated LSP loss or paying upstream
        // without downstream success).
        let lsp_meta = lsp_store.namespaced(NodeNamespace::lsp_metadata());
        let public_peers: BTreeSet<fnn::fiber::types::Pubkey> =
            harness.peers.iter().copied().collect();
        for lsp_ch in lsp_store.get_all_channel_states() {
            if lsp_ch.state == ChannelState::ChannelReady
                && !public_peers.contains(&lsp_ch.remote_pubkey)
                && !tenant_channel_ids.contains(&lsp_ch.get_id())
            {
                coverage.record_never_violation("never:balance_conservation_violation");
                bail!(
                    "HostedChannelConservationOracle: LSP has ChannelReady hosted channel {} (remote={:?}) missing from every tenant store",
                    lsp_ch.get_id(),
                    lsp_ch.remote_pubkey,
                );
            }
        }
        let deliveries = lsp_meta.list_lsp_payment_deliveries().map_err(|err| {
            anyhow::anyhow!("HostedChannelConservationOracle: list_lsp_payment_deliveries: {err}")
        })?;
        let lsp_pubkey = harness.peers[lsp_node];
        for delivery in deliveries {
            if !delivery.status.is_final() {
                continue;
            }
            let session_key = delivery.request.hosted_session_key();
            let downstream_status = lsp_store
                .get_payment_session(session_key)
                .map(|s| s.effective_status(&lsp_store));
            let delivery_key = delivery.key();
            let upstream_tlc = lsp_store
                .get_channel_actor_state(&delivery_key.incoming_channel_id)
                .and_then(|ch| {
                    ch.tlc_state
                        .get(&fnn::fiber_types::TLCId::Received(
                            delivery_key.incoming_tlc_id,
                        ))
                        .cloned()
                });
            let upstream_fulfilled = received.contains_key(&(
                delivery_key.incoming_channel_id,
                lsp_pubkey,
                delivery_key.incoming_tlc_id,
            )) || simulation::was_received_tlc_fulfilled(
                delivery_key.incoming_channel_id,
                lsp_pubkey,
                delivery_key.incoming_tlc_id,
            ) || ChannelActorStateStore::get_onchain_tlc_settlement(
                &lsp_store,
                &delivery_key.incoming_channel_id,
                fnn::fiber_types::TLCId::Received(delivery_key.incoming_tlc_id),
                &delivery.payment_hash,
            )
            .is_some_and(|r| r.preimage.is_some())
                || upstream_tlc.as_ref().is_some_and(|tlc| {
                    tlc_is_fulfilled(&lsp_store, &delivery_key.incoming_channel_id, tlc)
                });
            match &delivery.status {
                LspPaymentDeliveryStatus::Succeeded => {
                    if downstream_status != Some(PaymentStatus::Success) {
                        coverage.record_never_violation("never:balance_conservation_violation");
                        bail!(
                            "HostedChannelConservationOracle: finalized Succeeded LSP delivery {} (tenant={}, upstream=({},{})) has non-Success downstream payment session ({downstream_status:?})",
                            delivery.payment_hash,
                            delivery.tenant_id,
                            delivery_key.incoming_channel_id,
                            delivery_key.incoming_tlc_id,
                        );
                    }
                    let tenant_store = lsp_store
                        .namespaced(NodeNamespace::hosted_tenant(delivery.tenant_id.as_str()));
                    if tenant_store.get_invoice(&delivery.payment_hash).is_some() {
                        let inv_status = tenant_store.get_invoice_status(&delivery.payment_hash);
                        if inv_status != Some(CkbInvoiceStatus::Paid) {
                            coverage.record_never_violation("never:balance_conservation_violation");
                            bail!(
                                "HostedChannelConservationOracle: finalized Succeeded LSP delivery {} (tenant={}) has non-Paid tenant invoice status ({inv_status:?})",
                                delivery.payment_hash,
                                delivery.tenant_id,
                            );
                        }
                    }
                    if !upstream_fulfilled {
                        coverage.record_never_violation("never:balance_conservation_violation");
                        bail!(
                            "HostedChannelConservationOracle: finalized Succeeded LSP delivery {} (tenant={}, upstream=({},{})) has unfulfilled upstream TLC ({:?}) — uncompensated LSP loss",
                            delivery.payment_hash,
                            delivery.tenant_id,
                            delivery_key.incoming_channel_id,
                            delivery_key.incoming_tlc_id,
                            upstream_tlc.as_ref().and_then(|t| t.removed_reason.as_ref()),
                        );
                    }
                }
                LspPaymentDeliveryStatus::Failed { reason } => {
                    if downstream_status == Some(PaymentStatus::Success) {
                        coverage.record_never_violation("never:balance_conservation_violation");
                        bail!(
                            "HostedChannelConservationOracle: finalized Failed LSP delivery {} (tenant={}, upstream=({},{}), reason={reason}) has Success downstream payment session — uncompensated LSP loss",
                            delivery.payment_hash,
                            delivery.tenant_id,
                            delivery_key.incoming_channel_id,
                            delivery_key.incoming_tlc_id,
                        );
                    }
                    if upstream_fulfilled {
                        coverage.record_never_violation("never:balance_conservation_violation");
                        bail!(
                            "HostedChannelConservationOracle: finalized Failed LSP delivery {} (tenant={}, upstream=({},{}), reason={reason}) has fulfilled upstream TLC — LSP retained sender funds without paying tenant",
                            delivery.payment_hash,
                            delivery.tenant_id,
                            delivery_key.incoming_channel_id,
                            delivery_key.incoming_tlc_id,
                        );
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }
}

/// Global Sphinx error-decoding oracle asserting that honest nodes never decode
/// `TlcErrorCode::InvalidOnionError` on any payment session or attempt.
pub(crate) struct OnionErrorOracle;

impl OnionErrorOracle {
    pub(crate) fn audit(harness: &Harness) -> Result<()> {
        for (node, name) in NAMES.iter().enumerate().take(harness.peers.len()) {
            if !harness.node_available(node) {
                continue;
            }
            let store = harness.store(node)?;
            let label = format!("node {name}");
            audit_payment_sessions_no_invalid_onion(&store, &label)?;
        }
        if let Some(lsp_node) = harness.lsp_node {
            if harness.node_available(lsp_node) {
                let store = harness.store(lsp_node)?;
                for ns in store.hosted_tenant_namespaces() {
                    let tenant_store = store.namespaced(ns.clone());
                    let label = format!("tenant {ns:?}");
                    audit_payment_sessions_no_invalid_onion(&tenant_store, &label)?;
                }
            }
        }
        Ok(())
    }
}

pub(crate) fn audit_payment_sessions_no_invalid_onion(
    store: &fnn::store::Store,
    label: &str,
) -> Result<()> {
    for session in store.get_all_payment_sessions() {
        let payment_hash = session.payment_hash();
        ensure!(
            session.last_error_code != Some(TlcErrorCode::InvalidOnionError)
                && !session
                    .last_error
                    .as_deref()
                    .is_some_and(|err| err.contains("InvalidOnionError")),
            "OnionErrorOracle: {label} payment {payment_hash} decoded InvalidOnionError (code={:?}, last_error={:?})",
            session.last_error_code,
            session.last_error
        );
        for attempt in session.attempts() {
            ensure!(
                !attempt
                    .last_error
                    .as_deref()
                    .is_some_and(|err| err.contains("InvalidOnionError")),
                "OnionErrorOracle: {label} payment {payment_hash} attempt {} decoded InvalidOnionError (last_error={:?})",
                attempt.id,
                attempt.last_error
            );
        }
    }
    Ok(())
}

/// Global watchtower watch-set oracle asserting that every online node's ready (active) channels
/// remain present in its enabled watchtower's durable store.
///
/// Catches bugs where unrelated lifecycle events (such as pruning an expired pending offer whose
/// `temporary_channel_id` collides with an active channel) accidentally call
/// `remove_watch_channel` on a live funded channel.
pub(crate) struct WatchtowerWatchSetOracle;

impl WatchtowerWatchSetOracle {
    pub(crate) fn audit(harness: &Harness) -> Result<()> {
        if let Some(towers) = &harness.watchtowers {
        let shared_external = harness.watchtower_disks.len() == 1
            && towers.len() > 1
            && towers[0].mode == crate::tower::TowerMode::External;
        for (node, tower) in towers.iter().enumerate().take(harness.peers.len()) {
            let server_idx = if shared_external { 0 } else { node };
            let server_tower = &towers[server_idx];
            if !harness.node_available(node)
                || !*server_tower.enabled.borrow()
                || harness
                    .watchtower_disks
                    .get(server_idx)
                    .is_some_and(|disk| disk.fatal_hit().is_some())
            {
                continue;
            }
            let Some(tower_store) = server_tower.store.borrow().clone() else {
                continue;
            };
            let enforce_removals = tower.mode == crate::tower::TowerMode::BuiltIn
                || tower.rpc.dropped_remove_watch_channel() == 0;
            let owner_node_id = if shared_external {
                NodeId::from_bytes(vec![node as u8 + 1])
            } else {
                NodeId::local()
            };
            let all_watched = tower_store.get_watch_channels_with_nodes();
            let watched_map: BTreeMap<Hash256, &fnn::watchtower::ChannelData> = all_watched
                .iter()
                .filter(|(owner, _)| *owner == owner_node_id)
                .map(|(_, data)| (data.channel_id, data))
                .collect();
            let node_store = harness.store(node)?;
            let node_channels = node_store.get_all_channel_states();
            let known_ids: BTreeSet<Hash256> =
                node_channels.iter().map(|state| state.get_id()).collect();
            for state in &node_channels {
                let channel_id = state.get_id();
                if state.state == ChannelState::ChannelReady {
                    let Some(watch_data) = watched_map.get(&channel_id) else {
                        bail!(
                            "WatchtowerWatchSetOracle: node {} active ChannelReady channel {channel_id} is missing from {} watchtower store",
                            NAMES[node],
                            server_tower.name(),
                        );
                    };
                    audit_watchtower_channel_parity(
                        &format!("node {}", NAMES[node]),
                        state,
                        watch_data,
                    )?;
                    if !state.tlc_state.waiting_ack {
                        let peer_state_opt = if let Some(peer_idx) = harness
                            .peers
                            .iter()
                            .position(|pk| *pk == state.remote_pubkey)
                        {
                            harness
                                .node_available(peer_idx)
                                .then(|| harness.channel(peer_idx, &channel_id))
                                .flatten()
                                .map(|st| (NAMES[peer_idx].to_string(), st))
                        } else if harness.lsp_node == Some(node) {
                            let lsp_meta = node_store.namespaced(NodeNamespace::lsp_metadata());
                            fnn::lsp::TenantRegistryStore::tenant_id_by_tenant_pubkey(
                                &lsp_meta,
                                &state.remote_pubkey,
                            )
                                .ok()
                                .flatten()
                                .and_then(|tid| {
                                    let tstore = node_store
                                        .namespaced(NodeNamespace::hosted_tenant(tid.as_str()));
                                    tstore
                                        .get_channel_actor_state(&channel_id)
                                        .map(|st| (format!("tenant:{tid}"), std::rc::Rc::new(st)))
                                })
                        } else {
                            None
                        };
                        if let Some((peer_label, peer_state)) = peer_state_opt {
                            if peer_state.state == ChannelState::ChannelReady
                                && !peer_state.tlc_state.waiting_ack
                            {
                                if let Some(remote_commit_tx) =
                                    peer_state.latest_commitment_transaction()
                                {
                                    ensure!(
                                        fnn::fiber_types::settlement_matches_commitment_tx(
                                            &remote_commit_tx,
                                            &watch_data.remote_settlement_data,
                                            watch_data.local_settlement_pubkey(),
                                            watch_data.remote_settlement_key,
                                            Some(true),
                                        ),
                                        "WatchtowerWatchSetOracle: node {} channel {channel_id} remote_settlement_data does not match peer {peer_label} latest_commitment_transaction",
                                        NAMES[node],
                                    );
                                }
                            }
                        }
                    }
                } else if matches!(
                    state.state,
                    ChannelState::Closed(flags)
                        if flags.contains(CloseFlags::WAITING_ONCHAIN_SETTLEMENT)
                ) || matches!(state.state, ChannelState::ShuttingDown(_))
                {
                    let Some(watch_data) = watched_map.get(&channel_id) else {
                        bail!(
                            "WatchtowerWatchSetOracle: node {} closing channel {channel_id} ({:?}) was prematurely removed from {} watchtower store before on-chain settlement completed",
                            NAMES[node],
                            state.state,
                            server_tower.name(),
                        );
                    };
                    audit_watchtower_channel_parity(
                        &format!("node {} closing", NAMES[node]),
                        state,
                        watch_data,
                    )?;
                    audit_closing_channel_watch_preimages(
                        &format!("node {}", NAMES[node]),
                        state,
                        &node_store,
                        &tower_store,
                        &owner_node_id,
                    )?;
                } else if enforce_removals
                    && matches!(
                        state.state,
                        ChannelState::Closed(flags)
                            if flags.contains(CloseFlags::FUNDING_ABORTED)
                                || flags.contains(CloseFlags::ABANDONED)
                                || (flags.contains(CloseFlags::COOPERATIVE)
                                    && !flags.contains(CloseFlags::WAITING_ONCHAIN_SETTLEMENT))
                    )
                {
                    ensure!(
                        !watched_map.contains_key(&channel_id),
                        "WatchtowerWatchSetOracle: node {} closed channel {channel_id} ({:?}) left orphan watchtower row in {}",
                        NAMES[node],
                        state.state,
                        server_tower.name(),
                    );
                }
            }
            if enforce_removals {
                for &watched_id in watched_map.keys() {
                    ensure!(
                        known_ids.contains(&watched_id),
                        "WatchtowerWatchSetOracle: node {} orphan watchtower row {watched_id} has no matching ChannelActorState in {}",
                        NAMES[node],
                        server_tower.name(),
                    );
                }
            }
            let require_receipt =
                server_tower.mode == crate::tower::TowerMode::BuiltIn || tower.rpc.hits() == 0;
            audit_watchtower_preimage_preservation(
                harness,
                &node_store,
                &tower_store,
                &owner_node_id,
                &format!("node {}", NAMES[node]),
                require_receipt,
            )?;
        }
        }
        if let Some(lsp_node) = harness.lsp_node {
            if harness.node_available(lsp_node) {
                let node_store = harness.store(lsp_node)?;
                let hosted_watched_rows = node_store.get_watch_channels_with_nodes();
                let should_audit_hosted = harness.watchtowers.is_some()
                    || !hosted_watched_rows.is_empty();
                if should_audit_hosted {
                use fnn::lsp::TenantRegistryStore;
                let lsp_meta = node_store.namespaced(NodeNamespace::lsp_metadata());
                if let Ok(tenants) = lsp_meta.list_tenants() {
                    for tenant in tenants {
                        let tenant_node_id =
                            fnn::lsp::tenant_watchtower_node_id(&tenant.tenant_pubkey);
                        let tenant_watched: BTreeMap<Hash256, &fnn::watchtower::ChannelData> =
                            hosted_watched_rows
                                .iter()
                                .filter(|(owner, _)| *owner == tenant_node_id)
                                .map(|(_, data)| (data.channel_id, data))
                                .collect();
                        let tenant_store = node_store
                            .namespaced(NodeNamespace::hosted_tenant(tenant.tenant_id.as_str()));
                        audit_watchtower_preimage_preservation(
                            harness,
                            &tenant_store,
                            &node_store,
                            &tenant_node_id,
                            &format!("hosted tenant {}", tenant.tenant_id),
                            true,
                        )?;
                        let tenant_channels = tenant_store.get_all_channel_states();
                        let tenant_known_ids: BTreeSet<Hash256> = tenant_channels
                            .iter()
                            .map(|state| state.get_id())
                            .collect();
                        for state in &tenant_channels {
                            let channel_id = state.get_id();
                            if state.state == ChannelState::ChannelReady {
                                let Some(watch_data) = tenant_watched.get(&channel_id) else {
                                    bail!(
                                        "WatchtowerWatchSetOracle: hosted tenant {} active ChannelReady channel {channel_id} is missing from LSP watchtower store under {tenant_node_id:?}",
                                        tenant.tenant_id,
                                    );
                                };
                                audit_watchtower_channel_parity(
                                    &format!("hosted tenant {}", tenant.tenant_id),
                                    state,
                                    watch_data,
                                )?;
                                if !state.tlc_state.waiting_ack {
                                    if let Some(lsp_state) =
                                        node_store.get_channel_actor_state(&channel_id)
                                    {
                                        if lsp_state.state == ChannelState::ChannelReady
                                            && !lsp_state.tlc_state.waiting_ack
                                        {
                                            if let Some(lsp_commit_tx) =
                                                lsp_state.latest_commitment_transaction()
                                            {
                                                ensure!(
                                                    fnn::fiber_types::settlement_matches_commitment_tx(
                                                        &lsp_commit_tx,
                                                        &watch_data.remote_settlement_data,
                                                        watch_data.local_settlement_pubkey(),
                                                        watch_data.remote_settlement_key,
                                                        Some(true),
                                                    ),
                                                    "WatchtowerWatchSetOracle: hosted tenant {} channel {channel_id} remote_settlement_data does not match LSP latest_commitment_transaction",
                                                    tenant.tenant_id,
                                                );
                                            }
                                        }
                                    }
                                }
                            } else if matches!(
                                state.state,
                                ChannelState::Closed(flags)
                                    if flags.contains(CloseFlags::WAITING_ONCHAIN_SETTLEMENT)
                            ) || matches!(state.state, ChannelState::ShuttingDown(_))
                            {
                                let Some(watch_data) = tenant_watched.get(&channel_id) else {
                                    bail!(
                                        "WatchtowerWatchSetOracle: hosted tenant {} closing channel {channel_id} ({:?}) was prematurely removed from LSP watchtower store under {tenant_node_id:?} before on-chain settlement completed",
                                        tenant.tenant_id,
                                        state.state,
                                    );
                                };
                                audit_watchtower_channel_parity(
                                    &format!("hosted tenant {} closing", tenant.tenant_id),
                                    state,
                                    watch_data,
                                )?;
                                audit_closing_channel_watch_preimages(
                                    &format!("hosted tenant {}", tenant.tenant_id),
                                    state,
                                    &tenant_store,
                                    &node_store,
                                    &tenant_node_id,
                                )?;
                            } else if matches!(
                                state.state,
                                ChannelState::Closed(flags)
                                    if flags.contains(CloseFlags::FUNDING_ABORTED)
                                        || flags.contains(CloseFlags::ABANDONED)
                                        || (flags.contains(CloseFlags::COOPERATIVE)
                                            && !flags.contains(
                                                CloseFlags::WAITING_ONCHAIN_SETTLEMENT
                                            ))
                            ) {
                                ensure!(
                                    !tenant_watched.contains_key(&channel_id),
                                    "WatchtowerWatchSetOracle: hosted tenant {} closed channel {channel_id} ({:?}) left orphan watchtower row",
                                    tenant.tenant_id,
                                    state.state,
                                );
                            }
                        }
                        for &watched_id in tenant_watched.keys() {
                            ensure!(
                                tenant_known_ids.contains(&watched_id),
                                "WatchtowerWatchSetOracle: hosted tenant {} orphan watchtower row {watched_id} has no matching ChannelActorState",
                                tenant.tenant_id,
                            );
                        }
                    }
                }
                }
            }
        }
        Ok(())
    }
}

fn is_hosted_tenant_peer(store: &fnn::store::Store, peer: &fnn::fiber::Pubkey) -> bool {
    use fnn::lsp::TenantRegistryStore;
    let lsp_meta = store.namespaced(NodeNamespace::lsp_metadata());
    lsp_meta
        .tenant_id_by_tenant_pubkey(peer)
        .ok()
        .flatten()
        .is_some()
}

fn audit_node_network_graph_closed_channels(
    harness: &Harness,
    node: usize,
    name: &str,
    store: &fnn::store::Store,
) -> Result<()> {
    // Closed channels must be marked down (removed from active `node_channels`) in the node's
    // local `NetworkGraph` so routing never selects closed channels (0c550e02).
    let peer_pubkey = harness.peers[node];
    let graph_arc = harness.nodes.borrow()[node]
        .node
        .as_ref()
        .map(|n| n.network_graph.clone());
    if let Some(graph_arc) = graph_arc {
        if let Ok(graph) = graph_arc.try_read() {
            let active_outpoints: BTreeSet<_> = graph
                .get_channels_by_peer(peer_pubkey)
                .map(|ch| ch.out_point().clone())
                .collect();
            for state in store.get_all_channel_states() {
                if state.is_closed() {
                    if let Some(outpoint) = state.get_funding_transaction_outpoint() {
                        ensure!(
                            !active_outpoints.contains(&outpoint),
                            "ConsistencyOracle: node {name} closed channel {} (outpoint {outpoint}) still active in NetworkGraph",
                            state.get_id()
                        );
                    }
                }
            }
        }
    }
    Ok(())
}

fn audit_watchtower_channel_parity(
    scope: &str,
    state: &ChannelActorState,
    watch_data: &fnn::watchtower::ChannelData,
) -> Result<()> {
    let channel_id = state.get_id();
    ensure!(
        watch_data.local_funding_pubkey == *state.get_local_funding_pubkey(),
        "WatchtowerWatchSetOracle: {scope} channel {channel_id} local_funding_pubkey mismatch"
    );
    ensure!(
        watch_data.remote_funding_pubkey == *state.get_remote_funding_pubkey(),
        "WatchtowerWatchSetOracle: {scope} channel {channel_id} remote_funding_pubkey mismatch"
    );
    ensure!(
        watch_data.funding_udt_type_script == state.funding_udt_type_script,
        "WatchtowerWatchSetOracle: {scope} channel {channel_id} funding_udt_type_script mismatch"
    );
    ensure!(
        watch_data.local_settlement_pubkey() == state.get_local_channel_public_keys().tlc_base_key,
        "WatchtowerWatchSetOracle: {scope} channel {channel_id} local_settlement_pubkey mismatch"
    );
    ensure!(
        watch_data.remote_settlement_key == state.get_remote_channel_public_keys().tlc_base_key,
        "WatchtowerWatchSetOracle: {scope} channel {channel_id} remote_settlement_key mismatch"
    );
    ensure!(
        watch_data.channel_features == state.channel_features,
        "WatchtowerWatchSetOracle: {scope} channel {channel_id} channel_features mismatch"
    );
    if !state.tlc_state.waiting_ack {
        if let Some(commit_tx) = state.latest_commitment_transaction() {
            ensure!(
                fnn::fiber_types::settlement_matches_commitment_tx(
                    &commit_tx,
                    &watch_data.local_settlement_data,
                    watch_data.local_settlement_pubkey(),
                    watch_data.remote_settlement_key,
                    Some(false),
                ),
                "WatchtowerWatchSetOracle: {scope} channel {channel_id} local_settlement_data does not match latest_commitment_transaction"
            );
        }
    }
    let cn = state.get_current_commitment_numbers();
    // Fiber V2 `CommitmentNumbers::local` tracks the next commitment number we build for remote
    // (`INITIAL_COMMITMENT_NUMBER + 2 == 2` on a newly opened channel with zero revocations).
    // Each received `RevokeAndAckV2` revokes `ack.commitment_number - 1 == cn.local - 2`.
    if cn.local > 2 {
        let expected_rev = cn.local - 2;
        let rev_num = watch_data
            .revocation_data
            .as_ref()
            .map(|r| r.commitment_number);
        ensure!(
            rev_num == Some(expected_rev),
            "WatchtowerWatchSetOracle: {scope} channel {channel_id} revocation commitment_number {rev_num:?} != expected {expected_rev} (live cn.local={})",
            cn.local
        );
    }
    if !state.any_tlc_pending() && !state.tlc_state.waiting_ack {
        let (expected_local, expected_remote) = if state.funding_udt_type_script.is_none() {
            (
                state
                    .get_local_balance()
                    .saturating_add(u128::from(state.local_reserved_ckb_amount)),
                state
                    .get_remote_balance()
                    .saturating_add(u128::from(state.remote_reserved_ckb_amount)),
            )
        } else {
            (state.get_local_balance(), state.get_remote_balance())
        };
        for (slot_name, settlement) in [
            ("pending_remote_settlement", &watch_data.pending_remote_settlement_data),
            ("remote_settlement", &watch_data.remote_settlement_data),
            ("local_settlement", &watch_data.local_settlement_data),
        ] {
            ensure!(
                settlement.tlcs.is_empty(),
                "WatchtowerWatchSetOracle: {scope} channel {channel_id} {slot_name} retained {} stale TLC(s) when live channel is idle",
                settlement.tlcs.len()
            );
            ensure!(
                settlement.local_amount == expected_local
                    && settlement.remote_amount == expected_remote,
                "WatchtowerWatchSetOracle: {scope} channel {channel_id} {slot_name} balances ({}, {}) != live channel ({expected_local}, {expected_remote})",
                settlement.local_amount,
                settlement.remote_amount
            );
        }
    }
    Ok(())
}

/// Universal preimage-preservation oracle (WT-02): for every closed channel's on-chain TLC
/// settlement record, verify that:
/// 1. Any recorded `Some(preimage)` hashes to `tlc.payment_hash` under `tlc.hash_algorithm`.
/// 2. If the confirmed settlement transaction's witness contains a valid preimage unlock for that
///    TLC, `OnChainTlcSettlement.preimage` MUST be `Some(preimage)` (never dropped or overwritten
///    with `None` by a combined terminal settlement).
fn audit_watchtower_preimage_preservation(
    harness: &Harness,
    channel_store: &Store,
    watchtower_store: &Store,
    owner_node_id: &NodeId,
    scope: &str,
    require_receipt: bool,
) -> Result<()> {
    let commitment_code_hash = fnn::ckb::contracts::get_script_by_contract(
        fnn::ckb::contracts::Contract::CommitmentLock,
        &[],
    )
    .code_hash();
    for state in channel_store.get_all_channel_states() {
        if !state.is_closed() {
            continue;
        }
        let channel_id = state.get_id();
        // Collect every `(tx_hash, preimage, amount, expiry)` unlocked in the commitment-input
        // settlement witness across this channel's confirmed on-chain lineage so both offerer-side
        // and receiver-side dropped/overwritten OR completely missing receipts are caught.
        let mut lineage_preimages: Vec<(Hash256, Hash256, u128, u64)> = Vec::new();
        if let Some(funding_op) = state.get_funding_transaction_outpoint() {
            if let Some(close_tx_hash) = harness.chain.confirmed_spend(&funding_op) {
                let mut visited = BTreeSet::new();
                let mut queue = std::collections::VecDeque::new();
                visited.insert(close_tx_hash);
                queue.push_back((close_tx_hash, funding_op));
                while let Some((tx_hash, spent_op)) = queue.pop_front() {
                    let Some(tx) = harness.chain.confirmed_transaction(tx_hash) else {
                        continue;
                    };
                    if let Some(input_idx) = tx
                        .input_pts_iter()
                        .position(|op| op == spent_op)
                    {
                        for (preimage, amount, expiry) in
                            fnn::simulation::extract_settlement_witness_preimages(&tx, input_idx)
                        {
                            lineage_preimages.push((tx_hash, preimage, amount, expiry));
                        }
                    }
                    for (out_idx, output) in tx.outputs().into_iter().enumerate() {
                        if output.lock().code_hash() == commitment_code_hash {
                            let child_op = OutPoint::new(tx.hash(), out_idx as u32);
                            if let Some(next_hash) = harness.chain.confirmed_spend(&child_op) {
                                if visited.insert(next_hash) {
                                    queue.push_back((next_hash, child_op));
                                }
                            }
                        }
                    }
                }
            }
        }
        for tlc in state.tlc_state.all_tlcs() {
            let receipt = WatchtowerStore::get_onchain_tlc_settlement(
                channel_store,
                &NodeId::local(),
                &channel_id,
                tlc.tlc_id,
                &tlc.payment_hash,
            )
            .or_else(|| {
                WatchtowerStore::get_onchain_tlc_settlement(
                    watchtower_store,
                    owner_node_id,
                    &channel_id,
                    tlc.tlc_id,
                    &tlc.payment_hash,
                )
            });
            let matching_lineage = lineage_preimages.iter().find(|(_, p, amount, expiry)| {
                *amount == tlc.amount
                    && *expiry == tlc.expiry
                    && Hash256::from(tlc.hash_algorithm.hash(*p)) == tlc.payment_hash
            });
            let Some(receipt) = receipt else {
                if require_receipt
                    && !state.is_waiting_onchain_settlement()
                    && !tlc
                        .applied_flags
                        .contains(fnn::fiber_types::AppliedFlags::REMOVE)
                {
                    if let Some((tx_hash, revealed, _, _)) = matching_lineage {
                        bail!(
                            "WatchtowerPreimagePreservationOracle: {scope} channel {channel_id} tlc {:?} ({}) lineage tx {tx_hash} revealed matching preimage {revealed} in settlement witness but OnChainTlcSettlement receipt is completely missing",
                            tlc.tlc_id,
                            tlc.payment_hash
                        );
                    }
                }
                continue;
            };
            if let Some(preimage) = receipt.preimage {
                let derived: Hash256 = receipt.hash_algorithm.hash(preimage).into();
                ensure!(
                    derived == tlc.payment_hash,
                    "WatchtowerPreimagePreservationOracle: {scope} channel {channel_id} tlc {:?} recorded invalid preimage (derived {derived} != {})",
                    tlc.tlc_id,
                    tlc.payment_hash
                );
            } else {
                if let Some((tx_hash, revealed, _, _)) = matching_lineage {
                    bail!(
                        "WatchtowerPreimagePreservationOracle: {scope} channel {channel_id} tlc {:?} ({}) lineage tx {tx_hash} revealed matching preimage {revealed} in settlement witness but receipt recorded preimage=None",
                        tlc.tlc_id,
                        tlc.payment_hash
                    );
                }
                if let Some(watch_preimage) = watchtower_store
                    .get_watch_preimage(owner_node_id, &tlc.payment_hash)
                    .or_else(|| channel_store.get_preimage(&tlc.payment_hash))
                {
                    // If the on-chain settlement tx itself revealed `watch_preimage` in any witness,
                    // recording `preimage: None` indicates a dropped/overwritten preimage proof!
                    if let Some(tx) = harness.chain.confirmed_transaction(receipt.tx_hash) {
                        let needle: &[u8] = watch_preimage.as_ref();
                        let witness_has_preimage = tx.witnesses().into_iter().any(|witness| {
                            witness
                                .raw_data()
                                .windows(needle.len())
                                .any(|win| win == needle)
                        });
                        ensure!(
                            !witness_has_preimage,
                            "WatchtowerPreimagePreservationOracle: {scope} channel {channel_id} tlc {:?} settlement tx {} contains preimage in witness but receipt recorded preimage=None",
                            tlc.tlc_id,
                            receipt.tx_hash
                        );
                    }
                }
            }
        }
    }
    Ok(())
}

/// Verify that for a channel awaiting on-chain settlement or commitment confirmation, any
/// revealed preimage in `channel_store` for an unresolved received TLC is preserved in
/// `watchtower_store` under `owner_node_id`.
fn audit_closing_channel_watch_preimages(
    scope: &str,
    state: &ChannelActorState,
    channel_store: &Store,
    watchtower_store: &Store,
    owner_node_id: &NodeId,
) -> Result<()> {
    let channel_id = state.get_id();
    for tlc in &state.tlc_state.received_tlcs.tlcs {
        if tlc.removed_reason.is_some() {
            continue;
        }
        let Some(preimage) = channel_store.get_preimage(&tlc.payment_hash) else {
            continue;
        };
        let watched = watchtower_store.get_watch_preimage(owner_node_id, &tlc.payment_hash);
        ensure!(
            watched == Some(preimage),
            "WatchtowerWatchSetOracle: {scope} closing channel {channel_id} unresolved received TLC {} revealed preimage for payment {} is missing/mismatched in watchtower store (got={watched:?})",
            tlc.id(),
            tlc.payment_hash,
        );
    }
    Ok(())
}

/// Cryptographic MuSig2 nonce non-reuse ledger preventing private-key extraction from signing
/// two distinct messages with the same `(signer_key, pubnonce)` pair.
#[allow(dead_code)]
#[derive(Clone, Debug, Default)]
pub(crate) struct Musig2NonceLedger {
    records: BTreeMap<(Vec<u8>, Vec<u8>), Hash256>,
}

#[allow(dead_code)]
impl Musig2NonceLedger {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Record a MuSig2 partial signature for `(signer_key, pubnonce)` over `msg_digest`.
    /// Immediately errors if the same `(signer_key, pubnonce)` is ever asked to sign two
    /// different `msg_digest` values.
    pub(crate) fn record_signature(
        &mut self,
        signer_key: impl Into<Vec<u8>>,
        pubnonce: impl Into<Vec<u8>>,
        msg_digest: Hash256,
    ) -> Result<()> {
        let key = (signer_key.into(), pubnonce.into());
        ensure!(
            !key.0.is_empty() && !key.1.is_empty(),
            "Musig2NonceReuseOracle: empty signer_key or pubnonce for digest {msg_digest}"
        );
        if let Some(&prev_digest) = self.records.get(&key) {
            ensure!(
                prev_digest == msg_digest,
                "Musig2NonceReuseOracle: signer {} reused pubnonce {} across distinct messages ({prev_digest} != {msg_digest})",
                hex::encode(&key.0),
                hex::encode(&key.1),
            );
        } else {
            self.records.insert(key, msg_digest);
        }
        Ok(())
    }

    pub(crate) fn records(&self) -> &BTreeMap<(Vec<u8>, Vec<u8>), Hash256> {
        &self.records
    }

    pub(crate) fn len(&self) -> usize {
        self.records.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.records.is_empty()
    }
}

/// Audit a log of `(signer_key, pubnonce, msg_digest)` MuSig2 signing events and fail if any
/// `(signer_key, pubnonce)` pair was reused across two different message digests.
#[allow(dead_code)]
pub(crate) fn audit_no_musig2_nonce_reuse(events: &[(Vec<u8>, Vec<u8>, Hash256)]) -> Result<()> {
    let mut ledger = Musig2NonceLedger::new();
    for (signer_key, pubnonce, msg_digest) in events {
        ledger.record_signature(signer_key.clone(), pubnonce.clone(), *msg_digest)?;
    }
    Ok(())
}

/// Validate a pre-aggregated MuSig2 nonce registry map (non-empty signer keys and pubnonces).
#[allow(dead_code)]
pub(crate) fn check_musig2_nonce_registry(
    records: &BTreeMap<(Vec<u8>, Vec<u8>), Hash256>,
) -> Result<()> {
    for ((signer_key, pubnonce), digest) in records {
        ensure!(
            !signer_key.is_empty() && !pubnonce.is_empty(),
            "Musig2NonceReuseOracle: malformed empty signer_key or pubnonce entry for digest {digest}"
        );
    }
    Ok(())
}

/// Hosted LSP tenant lifecycle oracle verifying that finalized force-closed channels do not pin
/// a hosted tenant in an active/non-evictable state.
#[allow(dead_code)]
pub(crate) struct HostedTenantIdleOracle;

#[allow(dead_code)]
impl HostedTenantIdleOracle {
    pub(crate) fn assert_tenant_evicted(harness: &mut Harness, tenant_id: &TenantId) -> Result<()> {
        let lsp_node = harness
            .lsp_node
            .context("HostedTenantIdleOracle requires a configured LSP node")?;
        let store = harness.store(lsp_node)?;
        let tenant_store = store.namespaced(NodeNamespace::hosted_tenant(tenant_id.as_str()));
        for state in tenant_store.get_all_channel_states() {
            ensure!(
                state.is_closed() && !state.is_waiting_onchain_settlement(),
                "HostedTenantIdleOracle: tenant {tenant_id} still has non-final channel {} ({:?})",
                state.get_id(),
                state.state
            );
        }
        let active = harness.sample_resources_exact()?.lsp_active_tenants;
        ensure!(
            active == 0,
            "HostedTenantIdleOracle: tenant {tenant_id} remained pinned in active LSP runtimes (active_tenants={active}) after all channels finalized"
        );
        Ok(())
    }
}

/// Universal cross-node payment/invoice bijection and relay zero-loss oracle.
///
/// Mounted unconditionally at the end of every scenario so even non-Swarm scenarios cannot
/// Per-audit / per-tick read-through cache over a `ChannelActorStateStore` that eliminates
/// repeated SQLite V2 channel deserialization when evaluating `PaymentSession::effective_status`.
pub(crate) struct CachedChannelStore<'a, S> {
    inner: &'a S,
    by_outpoint: std::cell::RefCell<
        BTreeMap<ckb_types::packed::OutPoint, Option<ChannelActorState>>,
    >,
    by_id: std::cell::RefCell<BTreeMap<Hash256, Option<ChannelActorState>>>,
}

impl<'a, S> CachedChannelStore<'a, S> {
    pub(crate) fn new(inner: &'a S) -> Self {
        Self {
            inner,
            by_outpoint: std::cell::RefCell::new(BTreeMap::new()),
            by_id: std::cell::RefCell::new(BTreeMap::new()),
        }
    }

    pub(crate) fn from_preloaded(inner: &'a S, channels: &[ChannelActorState]) -> Self {
        let mut by_id = BTreeMap::new();
        let mut by_outpoint = BTreeMap::new();
        for ch in channels {
            by_id.insert(ch.id, Some(ch.clone()));
            if let Some(op) = ch.get_funding_transaction_outpoint() {
                by_outpoint.insert(op, Some(ch.clone()));
            }
        }
        Self {
            inner,
            by_outpoint: std::cell::RefCell::new(by_outpoint),
            by_id: std::cell::RefCell::new(by_id),
        }
    }
}

impl<S: ChannelActorStateStore> ChannelActorStateStore for CachedChannelStore<'_, S> {
    fn is_internal_channel(&self, pubkey: &fnn::fiber::Pubkey) -> std::result::Result<bool, String> {
        self.inner.is_internal_channel(pubkey)
    }

    fn trampoline_payment_session_for_tlc(
        &self,
        payment_hash: Hash256,
        channel_id: Hash256,
        tlc_id: u64,
    ) -> Option<fnn::fiber_types::PaymentSessionKey> {
        self.inner
            .trampoline_payment_session_for_tlc(payment_hash, channel_id, tlc_id)
    }

    fn has_active_hosted_delivery_for_tlc(
        &self,
        payment_hash: Hash256,
        channel_id: Hash256,
        tlc_id: u64,
    ) -> bool {
        self.inner
            .has_active_hosted_delivery_for_tlc(payment_hash, channel_id, tlc_id)
    }

    fn get_ordinary_trampoline_context(
        &self,
        payment_hash: Hash256,
    ) -> Option<fnn::fiber_types::TrampolineContext> {
        self.inner.get_ordinary_trampoline_context(payment_hash)
    }

    fn get_channel_actor_state(&self, id: &Hash256) -> Option<ChannelActorState> {
        if let Some(cached) = self.by_id.borrow().get(id) {
            return cached.clone();
        }
        let fetched = self.inner.get_channel_actor_state(id);
        self.by_id.borrow_mut().insert(*id, fetched.clone());
        fetched
    }

    fn insert_channel_actor_state(&self, state: ChannelActorState) {
        self.by_id.borrow_mut().remove(&state.id);
        if let Some(op) = state.get_funding_transaction_outpoint() {
            self.by_outpoint.borrow_mut().remove(&op);
        }
        self.inner.insert_channel_actor_state(state);
    }

    fn move_channel_actor_state(&self, old_id: &Hash256, state: ChannelActorState) {
        self.by_id.borrow_mut().remove(old_id);
        self.by_id.borrow_mut().remove(&state.id);
        self.by_outpoint.borrow_mut().clear();
        self.inner.move_channel_actor_state(old_id, state);
    }

    fn delete_channel_actor_state(&self, id: &Hash256) {
        self.by_id.borrow_mut().remove(id);
        self.by_outpoint.borrow_mut().clear();
        self.inner.delete_channel_actor_state(id);
    }

    fn get_channel_ids_by_pubkey(&self, pubkey: &fnn::fiber::Pubkey) -> Vec<Hash256> {
        self.inner.get_channel_ids_by_pubkey(pubkey)
    }

    fn get_channel_states(
        &self,
        pubkey: Option<fnn::fiber::Pubkey>,
    ) -> Vec<(fnn::fiber::Pubkey, Hash256, ChannelState)> {
        self.inner.get_channel_states(pubkey)
    }

    fn get_channel_state_by_outpoint(
        &self,
        id: &ckb_types::packed::OutPoint,
    ) -> Option<ChannelActorState> {
        if let Some(cached) = self.by_outpoint.borrow().get(id) {
            return cached.clone();
        }
        let fetched = self.inner.get_channel_state_by_outpoint(id);
        self.by_outpoint
            .borrow_mut()
            .insert(id.clone(), fetched.clone());
        fetched
    }

    fn get_all_channel_states(&self) -> Vec<ChannelActorState> {
        self.inner.get_all_channel_states()
    }

    fn insert_payment_custom_records(
        &self,
        payment_hash: &Hash256,
        custom_records: fnn::fiber_types::PaymentCustomRecords,
    ) {
        self.inner
            .insert_payment_custom_records(payment_hash, custom_records);
    }

    fn get_payment_custom_records(
        &self,
        payment_hash: &Hash256,
    ) -> Option<fnn::fiber_types::PaymentCustomRecords> {
        self.inner.get_payment_custom_records(payment_hash)
    }

    fn insert_payment_hold_tlc(&self, payment_hash: Hash256, hold_tlc: fnn::fiber::types::HoldTlc) {
        self.inner.insert_payment_hold_tlc(payment_hash, hold_tlc);
    }

    fn remove_payment_hold_tlc(&self, payment_hash: &Hash256, channel_id: &Hash256, tlc_id: u64) {
        self.inner
            .remove_payment_hold_tlc(payment_hash, channel_id, tlc_id);
    }

    fn get_payment_hold_tlcs(&self, payment_hash: Hash256) -> Vec<fnn::fiber::types::HoldTlc> {
        self.inner.get_payment_hold_tlcs(payment_hash)
    }

    fn get_node_hold_tlcs(
        &self,
    ) -> fnn::fiber::collections::HashMap<Hash256, Vec<fnn::fiber::types::HoldTlc>> {
        self.inner.get_node_hold_tlcs()
    }

    fn get_onchain_tlc_settlement(
        &self,
        channel_id: &Hash256,
        tlc_id: fnn::fiber_types::TLCId,
        payment_hash: &Hash256,
    ) -> Option<fnn::fiber::onchain_tlc_reconcile::OnChainTlcSettlement> {
        self.inner
            .get_onchain_tlc_settlement(channel_id, tlc_id, payment_hash)
    }

    fn store_shutdown_settlement_record(
        &self,
        channel_id: &Hash256,
        record: &fnn::fiber_types::ShutdownSettlementRecord,
    ) {
        self.inner
            .store_shutdown_settlement_record(channel_id, record);
    }

    fn get_shutdown_settlement_record(
        &self,
        channel_id: &Hash256,
    ) -> Option<fnn::fiber_types::ShutdownSettlementRecord> {
        self.inner.get_shutdown_settlement_record(channel_id)
    }

    fn delete_shutdown_settlement_record(&self, channel_id: &Hash256) {
        self.inner.delete_shutdown_settlement_record(channel_id);
    }
}

/// Global oracle verifying cross-node payment/invoice agreement and universal relay conservation
/// across ALL scenarios (not just swarm `Ledger`). Prevents non-swarm fixtures from silently
/// letting a `Success` non-keysend payment disagree with the payee's invoice status/preimage
/// or letting a relay fulfill a downstream `Offered` TLC without settling its upstream `Received` TLC.
pub(crate) struct UniversalPaymentAndRelayOracle;

impl UniversalPaymentAndRelayOracle {
    pub(crate) fn audit(harness: &Harness) -> Result<()> {
        use fnn::cch::CchOrderStore;
        use fnn::lsp::TenantRegistryStore;
        let mut node_stores: BTreeMap<fnn::fiber::Pubkey, (String, Store)> = BTreeMap::new();
        let mut all_nodes_online = true;
        for (node, &name) in NAMES.iter().enumerate().take(harness.peers.len()) {
            if !harness.node_available(node) {
                all_nodes_online = false;
                continue;
            }
            if let Ok(store) = harness.store(node) {
                node_stores.insert(harness.peers[node], (name.to_string(), store));
            }
        }
        if let Some(lsp_node) = harness.lsp_node {
            if harness.node_available(lsp_node) {
                if let Ok(lsp_store) = harness.store(lsp_node) {
                    let lsp_meta = lsp_store.namespaced(NodeNamespace::lsp_metadata());
                    if let Ok(tenants) = lsp_meta.list_tenants() {
                        for t in tenants {
                            let tstore = lsp_store
                                .namespaced(NodeNamespace::hosted_tenant(t.tenant_id.as_str()));
                            node_stores.entry(t.tenant_pubkey).or_insert_with(|| {
                                (format!("tenant:{}", t.tenant_id.as_str()), tstore)
                            });
                        }
                    }
                }
            }
        }
        // Collect all payment hashes that succeeded on ANY store (or belong to CCH orders) so we
        // can detect a `Failed` payment vs `Paid` invoice split-brain without false positives when
        // a second payer legitimately won a race for the same invoice.
        let mut succeeded_hashes: BTreeSet<Hash256> = BTreeSet::new();
        let mut cached_by_pk: BTreeMap<fnn::fiber::Pubkey, Vec<ChannelActorState>> =
            BTreeMap::new();
        let mut sessions_by_pk: BTreeMap<fnn::fiber::Pubkey, Vec<fnn::fiber_types::PaymentSession>> =
            BTreeMap::new();
        for (&pk, (_, store)) in &node_stores {
            let channels = store.get_all_channel_states();
            let cached = CachedChannelStore::from_preloaded(store, &channels);
            let sessions = store.get_all_payment_sessions();
            for session in &sessions {
                if !session.is_dry_run()
                    && session.effective_status(&cached) == PaymentStatus::Success
                {
                    succeeded_hashes.insert(session.payment_hash());
                }
            }
            for hash in store.get_cch_order_keys_iter() {
                if let Ok(order) = store.get_cch_order(&hash) {
                    if matches!(
                        order.status,
                        fnn::fiber_types::CchOrderStatus::Success
                            | fnn::fiber_types::CchOrderStatus::OutgoingSuccess
                    ) {
                        succeeded_hashes.insert(hash);
                    }
                }
            }
            cached_by_pk.insert(pk, channels);
            sessions_by_pk.insert(pk, sessions);
        }
        // 1. Cross-node Payment <-> Invoice bijection & preimage consistency.
        for (&payer_pk, (payer_name, payer_store)) in &node_stores {
            let cached_payer =
                CachedChannelStore::from_preloaded(payer_store, &cached_by_pk[&payer_pk]);
            for session in &sessions_by_pk[&payer_pk] {
                if session.is_dry_run()
                    || session.session_key().upstream_tlc_key.is_some()
                    || session.request.keysend
                    || session.request.trampoline_context.is_some()
                {
                    continue;
                }
                let eff = session.effective_status(&cached_payer);
                let hash = session.payment_hash();
                let Some((payee_name, payee_store)) =
                    node_stores.get(&session.request.target_pubkey)
                else {
                    continue;
                };
                if eff == PaymentStatus::Failed {
                    if all_nodes_online
                        && !succeeded_hashes.contains(&hash)
                        && payee_store.get_invoice_status(&hash) == Some(CkbInvoiceStatus::Paid)
                    {
                        bail!(
                            "UniversalPaymentAndRelayOracle: payer {payer_name} ({payer_pk:?}) has Failed payment {hash} while payee {payee_name} marked invoice Paid with no winning payer"
                        );
                    }
                    continue;
                }
                if eff != PaymentStatus::Success {
                    continue;
                }
                if payee_store.get_invoice(&hash).is_none() {
                    ensure!(
                        session.request.invoice.is_none(),
                        "UniversalPaymentAndRelayOracle: payer {payer_name} ({payer_pk:?}) has invoice-backed Success payment {hash} but payee {payee_name} has no stored invoice"
                    );
                    continue;
                }
                let inv_status = payee_store.get_invoice_status(&hash);
                ensure!(
                    inv_status == Some(CkbInvoiceStatus::Paid),
                    "UniversalPaymentAndRelayOracle: payer {payer_name} ({payer_pk:?}) has Success payment {hash} but payee {payee_name} invoice status is {inv_status:?}"
                );
                if let (Some(sess_pre), Some(inv_pre)) =
                    (session.payment_preimage(), payee_store.get_preimage(&hash))
                {
                    ensure!(
                        sess_pre == inv_pre,
                        "UniversalPaymentAndRelayOracle: payer {payer_name} payment {hash} preimage disagrees with payee {payee_name} invoice store"
                    );
                }
            }
        }
        // 2. Universal relay zero-loss + value/preimage conservation: every fulfilled forwarded
        //    `Offered` TLC (pruned or live) must have its paired upstream `Received` TLC fulfilled
        //    (pruned, live, or on-chain) with matching hash, matching preimage, and `in_amount >= out_amount`.
        for (&relay_pk, (relay_name, relay_store)) in &node_stores {
            let channels: BTreeMap<Hash256, ChannelActorState> = cached_by_pk[&relay_pk]
                .iter()
                .map(|st| (st.get_id(), st.clone()))
                .collect();
            let verify_upstream = |in_channel: Hash256,
                                   in_tlc_id: u64,
                                   out_hash: Hash256,
                                   out_amount: u128,
                                   out_preimage: Option<Hash256>,
                                   desc: &str|
             -> Result<()> {
                if let Some(rec) = simulation::received_tlc_fulfill(in_channel, relay_pk, in_tlc_id)
                {
                    ensure!(
                        rec.payment_hash == out_hash,
                        "UniversalPaymentAndRelayOracle: relay {relay_name} {desc} upstream Received ({in_channel}, {in_tlc_id}) payment_hash {} != downstream {out_hash}",
                        rec.payment_hash
                    );
                    ensure!(
                        rec.amount >= out_amount,
                        "UniversalPaymentAndRelayOracle: relay {relay_name} {desc} upstream Received ({in_channel}, {in_tlc_id}) amount {} < downstream {out_amount} — relay fee/value loss",
                        rec.amount
                    );
                    if let (Some(in_pre), Some(out_pre)) = (rec.payment_preimage, out_preimage) {
                        ensure!(
                            in_pre == out_pre,
                            "UniversalPaymentAndRelayOracle: relay {relay_name} {desc} upstream Received ({in_channel}, {in_tlc_id}) preimage disagrees with downstream"
                        );
                    }
                    return Ok(());
                }
                if let Some(onchain) = ChannelActorStateStore::get_onchain_tlc_settlement(
                    relay_store,
                    &in_channel,
                    fnn::fiber_types::TLCId::Received(in_tlc_id),
                    &out_hash,
                ) {
                    let Some(in_pre) = onchain.preimage else {
                        bail!(
                            "UniversalPaymentAndRelayOracle: relay {relay_name} {desc} upstream Received ({in_channel}, {in_tlc_id}) settled on-chain WITHOUT preimage (timeout loss)"
                        );
                    };
                    let computed_hash: Hash256 = onchain.hash_algorithm.hash(in_pre).into();
                    ensure!(
                        computed_hash == out_hash,
                        "UniversalPaymentAndRelayOracle: relay {relay_name} {desc} on-chain upstream preimage hashes to {computed_hash} != {out_hash}"
                    );
                    if let Some(out_pre) = out_preimage {
                        ensure!(
                            in_pre == out_pre,
                            "UniversalPaymentAndRelayOracle: relay {relay_name} {desc} on-chain upstream Received ({in_channel}, {in_tlc_id}) preimage disagrees with downstream"
                        );
                    }
                    if let Some(tlc) = channels
                        .get(&in_channel)
                        .and_then(|ch| ch.get_received_tlc(fnn::fiber_types::TLCId::Received(in_tlc_id)))
                    {
                        ensure!(
                            tlc.amount >= out_amount,
                            "UniversalPaymentAndRelayOracle: relay {relay_name} {desc} on-chain upstream Received ({in_channel}, {in_tlc_id}) amount {} < downstream {out_amount}",
                            tlc.amount
                        );
                    }
                    return Ok(());
                }
                if let Some(ch) = channels.get(&in_channel) {
                    if let Some(tlc) =
                        ch.get_received_tlc(fnn::fiber_types::TLCId::Received(in_tlc_id))
                    {
                        if let Some(fnn::fiber_types::RemoveTlcReason::RemoveTlcFulfill(f)) =
                            &tlc.removed_reason
                        {
                            ensure!(
                                tlc.payment_hash == out_hash && tlc.amount >= out_amount,
                                "UniversalPaymentAndRelayOracle: relay {relay_name} {desc} live upstream Received ({in_channel}, {in_tlc_id}) hash/amount mismatch (in={}, out={out_amount})",
                                tlc.amount
                            );
                            if let Some(out_pre) = out_preimage {
                                ensure!(
                                    f.payment_preimage == out_pre,
                                    "UniversalPaymentAndRelayOracle: relay {relay_name} {desc} live upstream Received ({in_channel}, {in_tlc_id}) preimage disagrees with downstream"
                                );
                            }
                            return Ok(());
                        }
                        if ch.is_waiting_onchain_settlement()
                            && !matches!(
                                tlc.removed_reason,
                                Some(fnn::fiber_types::RemoveTlcReason::RemoveTlcFail(_))
                            )
                        {
                            ensure!(
                                tlc.payment_hash == out_hash && tlc.amount >= out_amount,
                                "UniversalPaymentAndRelayOracle: relay {relay_name} {desc} waiting-onchain upstream Received ({in_channel}, {in_tlc_id}) hash/amount mismatch"
                            );
                            return Ok(());
                        }
                    }
                }
                bail!(
                    "UniversalPaymentAndRelayOracle: relay {relay_name} {desc} without fulfilling upstream Received TLC ({in_channel}, {in_tlc_id}) — uncompensated relay loss"
                )
            };
            for pruned in simulation::pruned_relay_offered_fulfills(relay_pk) {
                verify_upstream(
                    pruned.in_channel,
                    pruned.in_tlc_id,
                    pruned.payment_hash,
                    pruned.out_amount,
                    Some(pruned.payment_preimage),
                    &format!(
                        "pruned fulfilled forwarded Offered TLC ({}, {}) for {}",
                        pruned.out_channel, pruned.out_tlc_id, pruned.payment_hash
                    ),
                )?;
            }
            for (out_channel, ch) in &channels {
                for tlc in &ch.tlc_state.offered_tlcs.tlcs {
                    let Some((in_channel, in_tlc_id)) = tlc.forwarding_tlc else {
                        continue;
                    };
                    let downstream_preimage = match &tlc.removed_reason {
                        Some(fnn::fiber_types::RemoveTlcReason::RemoveTlcFulfill(f)) => {
                            Some(Some(f.payment_preimage))
                        }
                        _ => ChannelActorStateStore::get_onchain_tlc_settlement(
                            relay_store,
                            out_channel,
                            tlc.tlc_id,
                            &tlc.payment_hash,
                        )
                        .and_then(|r| r.preimage.map(Some)),
                    };
                    if let Some(out_pre) = downstream_preimage {
                        verify_upstream(
                            in_channel,
                            in_tlc_id,
                            tlc.payment_hash,
                            tlc.amount,
                            out_pre,
                            &format!(
                                "live fulfilled forwarded Offered TLC ({out_channel}, {}) for {}",
                                tlc.id(),
                                tlc.payment_hash
                            ),
                        )?;
                    }
                }
            }
            // 2b. Trampoline relay zero-loss + value/preimage conservation: every successful
            //     trampoline relay PaymentSession must have every upstream `previous_tlc`
            //     fulfilled (pruned, live, or on-chain) with matching hash/preimage and
            //     total upstream `in_amount >= downstream_paid_amount`; every Failed trampoline
            //     relay session must have ZERO fulfilled upstream `previous_tlcs` (no theft).
            let cached_relay =
                CachedChannelStore::from_preloaded(relay_store, &cached_by_pk[&relay_pk]);
            for session in &sessions_by_pk[&relay_pk] {
                if session.is_dry_run() {
                    continue;
                }
                let Some(trampoline) = &session.request.trampoline_context else {
                    continue;
                };
                let eff = session.effective_status(&cached_relay);
                let out_hash = session.payment_hash();
                if eff == PaymentStatus::Failed {
                    let mut seen_prev: BTreeSet<(Hash256, u64)> = BTreeSet::new();
                    for prev in &trampoline.previous_tlcs {
                        let in_ch = prev.prev_channel_id;
                        let in_tlc = prev.prev_tlc_id;
                        if !seen_prev.insert((in_ch, in_tlc)) {
                            continue;
                        }
                        ensure!(
                            simulation::received_tlc_fulfill(in_ch, relay_pk, in_tlc).is_none(),
                            "UniversalPaymentAndRelayOracle: Failed trampoline relay {relay_name} session {out_hash} fulfilled upstream ({in_ch}, {in_tlc}) off-chain — trampoline theft"
                        );
                        ensure!(
                            ChannelActorStateStore::get_onchain_tlc_settlement(
                                relay_store,
                                &in_ch,
                                fnn::fiber_types::TLCId::Received(in_tlc),
                                &out_hash,
                            )
                            .is_none_or(|r| r.preimage.is_none()),
                            "UniversalPaymentAndRelayOracle: Failed trampoline relay {relay_name} session {out_hash} fulfilled upstream ({in_ch}, {in_tlc}) on-chain — trampoline theft"
                        );
                        if let Some(tlc) = channels.get(&in_ch).and_then(|ch| {
                            ch.get_received_tlc(fnn::fiber_types::TLCId::Received(in_tlc))
                        }) {
                            ensure!(
                                !matches!(
                                    tlc.removed_reason,
                                    Some(fnn::fiber_types::RemoveTlcReason::RemoveTlcFulfill(_))
                                ),
                                "UniversalPaymentAndRelayOracle: Failed trampoline relay {relay_name} session {out_hash} marked live upstream ({in_ch}, {in_tlc}) RemoveTlcFulfill — trampoline theft"
                            );
                        }
                    }
                    continue;
                }
                if eff != PaymentStatus::Success {
                    continue;
                }
                let out_preimage = session.payment_preimage();
                let downstream_paid: u128 = session
                    .attempts()
                    .filter(|a| a.is_success())
                    .map(|a| a.route.nodes.first().map_or(0, |hop| hop.amount))
                    .sum();
                let mut upstream_total: u128 = 0;
                let mut seen_prev: BTreeSet<(Hash256, u64)> = BTreeSet::new();
                for prev in &trampoline.previous_tlcs {
                    let in_ch = prev.prev_channel_id;
                    let in_tlc = prev.prev_tlc_id;
                    if !seen_prev.insert((in_ch, in_tlc)) {
                        continue;
                    }
                    // Verify each upstream TLC is fulfilled with matching hash & preimage.
                    verify_upstream(
                        in_ch,
                        in_tlc,
                        out_hash,
                        0,
                        out_preimage,
                        &format!("trampoline relay session {out_hash}"),
                    )?;
                    if let Some(rec) = simulation::received_tlc_fulfill(in_ch, relay_pk, in_tlc) {
                        upstream_total = upstream_total.saturating_add(rec.amount);
                    } else if let Some(tlc) = channels
                        .get(&in_ch)
                        .and_then(|ch| ch.get_received_tlc(fnn::fiber_types::TLCId::Received(in_tlc)))
                    {
                        upstream_total = upstream_total.saturating_add(tlc.amount);
                    } else if let Some(record) =
                        ChannelActorStateStore::get_shutdown_settlement_record(relay_store, &in_ch)
                    {
                        let onchain_amt: u128 = record
                            .settlement_data
                            .tlcs
                            .iter()
                            .filter(|t| {
                                let local_id = if record.for_remote {
                                    t.tlc_id
                                } else {
                                    t.tlc_id.flip()
                                };
                                t.payment_hash == out_hash
                                    && local_id == fnn::fiber_types::TLCId::Received(in_tlc)
                            })
                            .map(|t| t.payment_amount)
                            .sum();
                        ensure!(
                            onchain_amt > 0,
                            "UniversalPaymentAndRelayOracle: trampoline relay {relay_name} session {out_hash} upstream ({in_ch}, {in_tlc}) missing from shutdown settlement record"
                        );
                        upstream_total = upstream_total.saturating_add(onchain_amt);
                    } else {
                        bail!(
                            "UniversalPaymentAndRelayOracle: trampoline relay {relay_name} session {out_hash} upstream ({in_ch}, {in_tlc}) amount unrecoverable"
                        );
                    }
                }
                ensure!(
                    !seen_prev.is_empty(),
                    "UniversalPaymentAndRelayOracle: trampoline relay {relay_name} session {out_hash} succeeded with empty previous_tlcs"
                );
                ensure!(
                    upstream_total >= downstream_paid,
                    "UniversalPaymentAndRelayOracle: trampoline relay {relay_name} session {out_hash} upstream total {upstream_total} < downstream paid {downstream_paid} — uncompensated trampoline relay loss"
                );
            }
        }
        Ok(())
    }
}

/// Global oracle verifying gossip / `NetworkGraph` convergence: no funding cell that is already
/// confirmed-spent on-chain may remain active in any online node's local `NetworkGraph`.
pub(crate) struct GossipConvergenceOracle;

impl GossipConvergenceOracle {
    pub(crate) fn audit(harness: &Harness) -> Result<()> {
        for (node, &peer_pubkey) in harness.peers.iter().enumerate() {
            if !harness.node_available(node) {
                continue;
            }
            let graph_arc = harness.nodes.borrow()[node]
                .node
                .as_ref()
                .map(|n| n.network_graph.clone());
            let Some(graph_arc) = graph_arc else {
                continue;
            };
            let Ok(graph) = graph_arc.try_read() else {
                continue;
            };
            let Ok(store) = harness.store(node) else {
                continue;
            };
            for ch in graph.get_channels_by_peer(peer_pubkey) {
                let both_disabled = ch.update_of_node1.as_ref().is_some_and(|u| !u.enabled)
                    && ch.update_of_node2.as_ref().is_some_and(|u| !u.enabled);
                let local_still_open = store
                    .get_channel_state_by_outpoint(ch.out_point())
                    .is_some_and(|st| !st.is_closed());
                if !both_disabled
                    && !local_still_open
                    && harness.chain.confirmed_spend(ch.out_point()).is_some()
                {
                    bail!(
                        "GossipConvergenceOracle: online node {} NetworkGraph still retains active spent local channel outpoint {}",
                        NAMES[node],
                        ch.out_point()
                    );
                }
            }
        }
        Ok(())
    }
}

/// Global oracle checking channel-state symmetry across every pair of online public Fiber nodes
/// that share a `channel_id`: no `ChannelReady` split-brain, exact mirror balances, commitment
/// numbers, and next TLC IDs when both sides are `ChannelReady` with no pending TLCs.
pub(crate) struct PublicChannelSymmetryOracle;

impl PublicChannelSymmetryOracle {
    pub(crate) fn audit(harness: &Harness) -> Result<()> {
        let mut by_channel: BTreeMap<Hash256, Vec<(usize, ChannelActorState)>> = BTreeMap::new();
        for node in 0..harness.peers.len() {
            if !harness.node_available(node) {
                continue;
            }
            let Ok(store) = harness.store(node) else {
                continue;
            };
            for state in store.get_all_channel_states() {
                by_channel.entry(state.get_id()).or_default().push((node, state));
            }
        }
        for (channel_id, sides) in by_channel {
            ensure!(
                sides.len() <= 2,
                "PublicChannelSymmetryOracle: channel {channel_id} appeared on {} (>2) public nodes",
                sides.len()
            );
            if sides.len() != 2 {
                if let Some((node_a, a)) = sides.first() {
                    let must_exist_on_peer = a.state == ChannelState::ChannelReady
                        || matches!(a.state, ChannelState::ShuttingDown(_))
                        || matches!(
                            a.state,
                            ChannelState::Closed(f)
                                if !f.intersects(CloseFlags::FUNDING_ABORTED | CloseFlags::ABANDONED)
                        );
                    if must_exist_on_peer {
                        if let Some(peer_idx) =
                            harness.peers.iter().position(|pk| *pk == a.remote_pubkey)
                        {
                            if harness.node_available(peer_idx) {
                                bail!(
                                    "PublicChannelSymmetryOracle: one-sided channel loss — {:?} channel {channel_id} present on {} but missing from online peer {}",
                                    a.state,
                                    NAMES[*node_a],
                                    NAMES[peer_idx]
                                );
                            }
                        }
                    }
                }
                continue;
            }
            let (node_a, a) = &sides[0];
            let (node_b, b) = &sides[1];
            let a_ready = a.state == ChannelState::ChannelReady;
            let b_ready = b.state == ChannelState::ChannelReady;
            ensure!(
                a_ready == b_ready,
                "PublicChannelSymmetryOracle: channel {channel_id} split-brain between {} ({:?}) and {} ({:?})",
                NAMES[*node_a],
                a.state,
                NAMES[*node_b],
                b.state
            );
            ensure!(
                a.funding_udt_type_script == b.funding_udt_type_script,
                "PublicChannelSymmetryOracle: channel {channel_id} funding_udt_type_script mismatch between {} and {}",
                NAMES[*node_a],
                NAMES[*node_b]
            );
            if a.get_funding_transaction_outpoint().is_some()
                && b.get_funding_transaction_outpoint().is_some()
            {
                ensure!(
                    a.get_funding_transaction_outpoint() == b.get_funding_transaction_outpoint(),
                    "PublicChannelSymmetryOracle: channel {channel_id} funding_outpoint mismatch between {} and {}",
                    NAMES[*node_a],
                    NAMES[*node_b]
                );
            }
            let is_canonical_closed = |st: &ChannelActorState| {
                matches!(
                    st.state,
                    ChannelState::Closed(f)
                        if !f.intersects(CloseFlags::FUNDING_ABORTED | CloseFlags::ABANDONED)
                )
            };
            if is_canonical_closed(a) && is_canonical_closed(b) {
                ensure!(
                    a.shutdown_transaction_hash.is_some()
                        && a.shutdown_transaction_hash == b.shutdown_transaction_hash,
                    "PublicChannelSymmetryOracle: closed channel {channel_id} disagrees on shutdown_transaction_hash ({:?} vs {:?})",
                    a.shutdown_transaction_hash,
                    b.shutdown_transaction_hash
                );
                if let (ChannelState::Closed(fa), ChannelState::Closed(fb)) = (a.state, b.state) {
                    ensure!(
                        fa.contains(CloseFlags::COOPERATIVE)
                            == fb.contains(CloseFlags::COOPERATIVE),
                        "PublicChannelSymmetryOracle: closed channel {channel_id} disagrees on COOPERATIVE flag ({fa:?} vs {fb:?})"
                    );
                }
            }
            if a_ready && b_ready {
                ensure!(
                    a.local_reserved_ckb_amount == b.remote_reserved_ckb_amount
                        && a.remote_reserved_ckb_amount == b.local_reserved_ckb_amount,
                    "PublicChannelSymmetryOracle: channel {channel_id} reserved_ckb mismatch between {} ({}, {}) and {} ({}, {})",
                    NAMES[*node_a],
                    a.local_reserved_ckb_amount,
                    a.remote_reserved_ckb_amount,
                    NAMES[*node_b],
                    b.local_reserved_ckb_amount,
                    b.remote_reserved_ckb_amount
                );
                ensure!(
                    a.get_local_balance() == b.get_remote_balance()
                        && a.get_remote_balance() == b.get_local_balance(),
                    "PublicChannelSymmetryOracle: channel {channel_id} balance mismatch between {} ({}, {}) and {} ({}, {})",
                    NAMES[*node_a],
                    a.get_local_balance(),
                    a.get_remote_balance(),
                    NAMES[*node_b],
                    b.get_local_balance(),
                    b.get_remote_balance()
                );
                ensure!(
                    a.get_local_commitment_number() == b.get_remote_commitment_number()
                        && a.get_remote_commitment_number() == b.get_local_commitment_number(),
                    "PublicChannelSymmetryOracle: channel {channel_id} commitment number mismatch between {} ({:?}) and {} ({:?})",
                    NAMES[*node_a],
                    a.get_current_commitment_numbers(),
                    NAMES[*node_b],
                    b.get_current_commitment_numbers()
                );
                ensure!(
                    a.tlc_state.offered_tlcs.next_tlc_id == b.tlc_state.received_tlcs.next_tlc_id
                        && a.tlc_state.received_tlcs.next_tlc_id
                            == b.tlc_state.offered_tlcs.next_tlc_id,
                    "PublicChannelSymmetryOracle: channel {channel_id} next_tlc_id mismatch between {} and {}",
                    NAMES[*node_a],
                    NAMES[*node_b]
                );
            }
        }
        Ok(())
    }
}

/// Global oracle verifying Failed-Op Atomicity: rejected RPCs/frames (e.g. `UpdateChannel` fee
/// overflow, oversized `OpenChannelV2` offers) must never leave corrupted channel policy or offer
/// state in durable storage across public nodes or hosted tenants.
pub(crate) struct FailedOpAtomicityOracle;

impl FailedOpAtomicityOracle {
    pub(crate) fn audit(harness: &Harness, coverage: &CoverageTracker) -> Result<()> {
        let check_store = |scope: &str, store: &Store| -> Result<()> {
            for state in store.get_all_channel_states() {
                if state.local_tlc_info.tlc_fee_proportional_millionths > u128::from(u64::MAX) {
                    coverage.record_never_violation("never:failed_op_atomicity_violation");
                    bail!(
                        "FailedOpAtomicityOracle: {scope} channel {} persisted unrepresentable local_tlc_info.tlc_fee_proportional_millionths={}",
                        state.get_id(),
                        state.local_tlc_info.tlc_fee_proportional_millionths
                    );
                }
                if state.local_tlc_info.tlc_expiry_delta
                    > fnn::fiber::config::MAX_PAYMENT_TLC_EXPIRY_LIMIT
                {
                    coverage.record_never_violation("never:failed_op_atomicity_violation");
                    bail!(
                        "FailedOpAtomicityOracle: {scope} channel {} persisted oversized local_tlc_info.tlc_expiry_delta={}",
                        state.get_id(),
                        state.local_tlc_info.tlc_expiry_delta
                    );
                }
                if let Some(remote) = state.remote_tlc_info.as_ref() {
                    if remote.tlc_fee_proportional_millionths > u128::from(u64::MAX) {
                        coverage.record_never_violation("never:failed_op_atomicity_violation");
                        bail!(
                            "FailedOpAtomicityOracle: {scope} channel {} persisted unrepresentable remote_tlc_info.tlc_fee_proportional_millionths={}",
                            state.get_id(),
                            remote.tlc_fee_proportional_millionths
                        );
                    }
                    if remote.tlc_expiry_delta > fnn::fiber::config::MAX_PAYMENT_TLC_EXPIRY_LIMIT {
                        coverage.record_never_violation("never:failed_op_atomicity_violation");
                        bail!(
                            "FailedOpAtomicityOracle: {scope} channel {} persisted oversized remote_tlc_info.tlc_expiry_delta={}",
                            state.get_id(),
                            remote.tlc_expiry_delta
                        );
                    }
                }
            }
            Ok(())
        };

        for (node, name) in NAMES.iter().enumerate().take(harness.peers.len()) {
            if !harness.node_available(node) {
                continue;
            }
            if let Ok(store) = harness.store(node) {
                check_store(name, &store)?;
            }
        }
        if let Some(lsp_node) = harness.lsp_node {
            if harness.node_available(lsp_node) {
                if let Ok(store) = harness.store(lsp_node) {
                    for ns in store.hosted_tenant_namespaces() {
                        let tstore = store.namespaced(ns.clone());
                        check_store(&format!("tenant:{ns:?}"), &tstore)?;
                    }
                }
            }
        }

        let never_snapshot = coverage.snapshot_never_gates();
        if never_snapshot
            .get("never:failed_op_atomicity_violation")
            .copied()
            .unwrap_or(0)
            > 0
        {
            bail!("FailedOpAtomicityOracle: failed-op atomicity violation recorded during run");
        }
        coverage.hit("global_oracle_failed_op_atomicity_checked");
        Ok(())
    }
}

/// Global Resource & Lifecycle oracle asserting at end of Swarm runs:
/// 1. Zero leaked pending offers past `DEFAULT_TO_BE_ACCEPTED_CHANNEL_TTL_MS` (300s).
/// 2. Every closed channel has no lingering `reestablishing` flag, and non-uncooperative closed
///    channels have zero pending TLCs (while finalized uncooperative closed channels retain zero
///    lingering `payment_hold_tlc` rows for their TLCs).
/// 3. Hosted LSP tenants whose openings and channels are all terminal are idle-evictable
///    (`ensure_idle` / `EvictTenant` succeeds).
pub(crate) struct ResourceLifecycleOracle;

impl ResourceLifecycleOracle {
    const PENDING_OFFER_TTL_MS: u64 = 300_000;

    /// Identify all hosted LSP tenants whose channels are all finalized-closed, whose opening
    /// records are all terminal (`ChannelReady` or `Failed`), and that have zero pending LSP
    /// payment deliveries.
    pub(crate) fn terminal_hosted_tenants(harness: &Harness) -> Result<Vec<TenantId>> {
        use fnn::fiber::channel::ChannelOpenRecordStore;
        use fnn::fiber_types::ChannelOpeningStatus;
        use fnn::lsp::TenantRegistryStore;

        let Some(lsp_node) = harness.lsp_node else {
            return Ok(Vec::new());
        };
        if !harness.node_available(lsp_node) {
            return Ok(Vec::new());
        }
        let store = harness.store(lsp_node)?;
        let lsp_meta = store.namespaced(NodeNamespace::lsp_metadata());
        let tenants = lsp_meta
            .list_tenants()
            .map_err(|e| anyhow::anyhow!("ResourceLifecycleOracle: list_tenants: {e}"))?;
        let pending_deliveries = lsp_meta
            .list_pending_lsp_payment_deliveries()
            .map_err(|e| {
                anyhow::anyhow!("ResourceLifecycleOracle: list_pending_deliveries: {e}")
            })?;

        let mut terminal = Vec::new();
        for tenant in tenants {
            if pending_deliveries
                .iter()
                .any(|d| d.tenant_id == tenant.tenant_id)
            {
                continue;
            }
            let tstore = store.namespaced(NodeNamespace::hosted_tenant(tenant.tenant_id.as_str()));
            let channels = tstore.get_all_channel_states();
            let all_channels_terminal = channels
                .iter()
                .all(|ch| ch.is_closed() && !ch.is_waiting_onchain_settlement());
            let all_openings_terminal = tstore.get_channel_open_records().into_iter().all(|rec| {
                matches!(
                    rec.status,
                    ChannelOpeningStatus::ChannelReady | ChannelOpeningStatus::Failed
                )
            });
            if all_channels_terminal && all_openings_terminal {
                terminal.push(tenant.tenant_id);
            }
        }
        Ok(terminal)
    }

    pub(crate) fn audit(
        harness: &Harness,
        pending_offers_by_node: &[(usize, Vec<fnn::fiber::network::PendingAcceptChannel>)],
        now_ms: u64,
        terminal_tenant_evict_errors: &[(TenantId, String)],
        coverage: &CoverageTracker,
    ) -> Result<()> {
        // 1. Zero leaked pending offers past TTL (300s).
        for (node, pending) in pending_offers_by_node {
            for offer in pending {
                let age_ms = now_ms.saturating_sub(offer.created_at);
                if age_ms > Self::PENDING_OFFER_TTL_MS {
                    coverage.record_never_violation("never:resource_lifecycle_violation");
                    bail!(
                        "ResourceLifecycleOracle: node {} leaked pending offer {} past TTL (age={}ms > {}ms)",
                        NAMES[*node],
                        offer.channel_id,
                        age_ms,
                        Self::PENDING_OFFER_TTL_MS
                    );
                }
            }
        }

        // 2. Closed channels must not linger in `reestablishing` or hold pending TLCs.
        Self::audit_closed_channels(harness, coverage)?;

        // 3. Hosted tenant idle-evictability (`ensure_idle`) when all openings/channels are terminal.
        if let Some((tenant_id, err)) = terminal_tenant_evict_errors.first() {
            coverage.record_never_violation("never:resource_lifecycle_violation");
            bail!(
                "ResourceLifecycleOracle: terminal hosted tenant {tenant_id} failed idle eviction (ensure_idle): {err}"
            );
        }

        // 4. Zero duplicate `send_after` hold-TLC timeout timers within a single actor lifecycle
        //    (catches periodic sweep timer leaks such as PR #1908 Review #2).
        Self::check_duplicate_hold_timers(coverage)?;

        coverage.hit("global_oracle_resource_lifecycle_checked");
        Ok(())
    }

    pub(crate) fn audit_closed_channels(
        harness: &Harness,
        coverage: &CoverageTracker,
    ) -> Result<()> {
        let check_closed_channels = |scope: &str, store: &Store| -> Result<()> {
            for (_, ch_id, ch_state) in store.get_channel_states(None) {
                if !ch_state.is_closed() {
                    continue;
                }
                let Some(state) = store.get_channel_actor_state(&ch_id) else {
                    continue;
                };
                if state.reestablishing {
                    coverage.record_never_violation("never:resource_lifecycle_violation");
                    bail!(
                        "ResourceLifecycleOracle: {scope} closed channel {} ({:?}) has lingering reestablishing=true",
                        state.get_id(),
                        state.state
                    );
                }
                if let ChannelState::Closed(flags) = state.state {
                    let is_uncooperative = flags.intersects(
                        CloseFlags::UNCOOPERATIVE_LOCAL | CloseFlags::UNCOOPERATIVE_REMOTE,
                    );
                    if !is_uncooperative && state.any_tlc_pending() {
                        coverage.record_never_violation("never:resource_lifecycle_violation");
                        bail!(
                            "ResourceLifecycleOracle: {scope} closed channel {} ({flags:?}) has lingering pending TLCs",
                            state.get_id()
                        );
                    }
                    if is_uncooperative && !state.is_waiting_onchain_settlement() {
                        for tlc in state.tlc_state.all_tlcs() {
                            let lingering = store
                                .get_payment_hold_tlcs(tlc.payment_hash)
                                .into_iter()
                                .any(|row| row.channel_id == state.get_id());
                            if lingering {
                                coverage
                                    .record_never_violation("never:resource_lifecycle_violation");
                                bail!(
                                    "ResourceLifecycleOracle: {scope} finalized uncooperative closed channel {} still has lingering payment_hold_tlc row for {}",
                                    state.get_id(),
                                    tlc.payment_hash
                                );
                            }
                        }
                    }
                }
            }
            Ok(())
        };

        for (node, name) in NAMES.iter().enumerate().take(harness.peers.len()) {
            if !harness.node_available(node) {
                continue;
            }
            if let Ok(store) = harness.store(node) {
                check_closed_channels(name, &store)?;
            }
        }
        if let Some(lsp_node) = harness.lsp_node {
            if harness.node_available(lsp_node) {
                if let Ok(store) = harness.store(lsp_node) {
                    for ns in store.hosted_tenant_namespaces() {
                        let tstore = store.namespaced(ns.clone());
                        check_closed_channels(&format!("tenant:{ns:?}"), &tstore)?;
                    }
                }
            }
        }
        Ok(())
    }

    pub(crate) fn check_duplicate_hold_timers(coverage: &CoverageTracker) -> Result<()> {
        if simulation::hold_timers_armed_count() > 0 {
            coverage.hit("resource_oracle_hold_timers_observed");
        }
        let duplicates = simulation::duplicate_hold_timers();
        if let Some((actor, payment_hash, channel_id, tlc_id, count)) = duplicates.first() {
            coverage.record_never_violation("never:resource_lifecycle_violation");
            bail!(
                "ResourceLifecycleOracle: duplicate hold-TLC send_after timer leak on actor {:?} \
                 for payment={} channel={} tlc_id={} (armed {} times in one actor lifecycle; total_leaks={})",
                actor,
                payment_hash,
                channel_id,
                tlc_id,
                count,
                duplicates.len()
            );
        }
        Ok(())
    }

    /// Audit payment actor lifecycle and payment index hygiene at quiescence:
    /// 1. Zero lingering live `PaymentActor`s (catches leaked `dry_run` actors / 60s timers).
    /// 2. Zero dangling `AttemptChannelIndex` rows for terminal sessions with no pending work.
    /// 3. Zero `PaymentSession`s stranded in `Created` when all persisted attempts are `Failed`.
    pub(crate) fn check_live_payment_actors(coverage: &CoverageTracker) -> Result<()> {
        let live_actors = simulation::live_payment_actors();
        if !live_actors.is_empty() {
            coverage.record_never_violation("never:resource_lifecycle_violation");
            bail!(
                "ResourceLifecycleOracle: {} lingering PaymentActor(s) still alive at quiescence: {:?}",
                live_actors.len(),
                live_actors
            );
        }
        Ok(())
    }

    pub(crate) fn audit_payment_resources(
        harness: &Harness,
        coverage: &CoverageTracker,
    ) -> Result<()> {
        Self::check_live_payment_actors(coverage)?;

        for (node, name) in NAMES.iter().enumerate().take(harness.peers.len()) {
            if !harness.node_available(node) {
                continue;
            }
            if let Ok(store) = harness.store(node) {
                Self::audit_payment_store_scope(name, &store, coverage)?;
            }
        }
        if let Some(lsp_node) = harness.lsp_node {
            if harness.node_available(lsp_node) {
                if let Ok(store) = harness.store(lsp_node) {
                    for ns in store.hosted_tenant_namespaces() {
                        let tstore = store.namespaced(ns.clone());
                        Self::audit_payment_store_scope(
                            &format!("tenant:{ns:?}"),
                            &tstore,
                            coverage,
                        )?;
                    }
                }
            }
        }
        coverage.hit("global_oracle_payment_resources_checked");
        Ok(())
    }

    pub(crate) fn audit_payment_store_scope(
        scope: &str,
        store: &Store,
        coverage: &CoverageTracker,
    ) -> Result<()> {
        use fnn::fiber_types::AttemptStatus;

        let _suppress = simulation::MarkSuppressionGuard::new();
        let sessions: BTreeMap<_, _> = store
            .get_all_payment_sessions()
            .into_iter()
            .map(|s| (s.session_key(), s))
            .collect();

        for (skey, session) in &sessions {
            if session.status == PaymentStatus::Created {
                let attempts = store.get_attempts(*skey);
                if !attempts.is_empty()
                    && attempts.iter().all(|a| a.status == AttemptStatus::Failed)
                {
                    coverage.record_never_violation("never:resource_lifecycle_violation");
                    bail!(
                        "ResourceLifecycleOracle: {scope} PaymentSession {skey:?} stranded in Created with {} Failed attempt(s) and zero active work",
                        attempts.len()
                    );
                }
            }
        }

        for (skey, attempt_id) in simulation::all_attempt_channel_index_entries(store) {
            let Some(session) = sessions.get(&skey) else {
                coverage.record_never_violation("never:resource_lifecycle_violation");
                bail!(
                    "ResourceLifecycleOracle: {scope} orphan AttemptChannelIndex row ({skey:?}, {attempt_id}) without PaymentSession"
                );
            };
            if session.status.is_final() && !session.has_pending_payment_work(store) {
                coverage.record_never_violation("never:resource_lifecycle_violation");
                bail!(
                    "ResourceLifecycleOracle: {scope} dangling AttemptChannelIndex row ({skey:?}, {attempt_id}) for final session ({:?}) with no pending work",
                    session.status
                );
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use fiber_store::StorageBackend;
    use fnn::fiber::Hash256;

    use super::{
        audit_no_musig2_nonce_reuse, check_musig2_nonce_registry, digest_sqlite_kv_readonly,
        with_error_oracle, CoverageTracker, Musig2NonceLedger,
    };

    #[test]
    fn error_oracle_catches_secret_in_structured_tracing_field() {
        let secret_hex = "a".repeat(64);
        let result = with_error_oracle(|oracle| {
            oracle.register_secrets(&[("test_secret".to_owned(), secret_hex.clone())]);
            tracing::info!(secret = %secret_hex, "structured field before message");
            let coverage = CoverageTracker::default();
            oracle.check(0, &coverage)
        });
        assert!(
            result
                .expect_err("ErrorOracle must catch secret in structured field before message")
                .to_string()
                .contains("SecretHygieneOracle caught secret leak"),
            "unexpected error"
        );
    }

    #[test]
    fn sabotage_payment_preimage_debug_log_caught_by_secret_hygiene_oracle() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = fnn::store::open_store_with_migration(
            dir.path(),
            true,
            fnn::fiber::config::DEFAULT_STORE_CHANNEL_CACHE_CAPACITY,
            Box::new(|_| true),
            Box::new(|_| {}),
        )
        .expect("open store");
        let preimage = Hash256::from([0x42u8; 32]);
        let payment_hash = Hash256::from([0x24u8; 32]);
        fnn::watchtower::WatchtowerStore::insert_watch_preimage(
            &store,
            fnn::fiber_types::NodeId::local(),
            payment_hash,
            preimage,
        );
        let stored = fnn::simulation::all_stored_preimages(&store);
        assert!(
            stored.contains(&(payment_hash, preimage)),
            "all_stored_preimages must discover watchtower preimages"
        );
        let result = with_error_oracle(|oracle| {
            oracle.register_payment_preimage("sabotage_preimage", preimage);
            tracing::debug!("unlock: Some({preimage:?}), unlock_amount: 100");
            let coverage = CoverageTracker::default();
            oracle.check(0, &coverage)
        });
        assert!(
            result
                .expect_err("SecretHygieneOracle must catch plaintext preimage in debug! log")
                .to_string()
                .contains("SecretHygieneOracle caught secret leak"),
            "unexpected error"
        );
    }

    #[test]
    fn digest_sqlite_kv_readonly_hashes_real_kv_store() {
        let dir = tempfile::tempdir().unwrap();
        let store = fiber_store::Store::open_db(dir.path()).unwrap();
        store.put(b"k1", b"v1");
        store.put(b"k2", b"v2");
        drop(store);
        let digest = digest_sqlite_kv_readonly(&dir.path().join("data.sqlite"));
        assert!(
            digest.is_some(),
            "digest_sqlite_kv_readonly must hash real kv_store table"
        );
    }

    #[test]
    fn musig2_nonce_ledger_detects_cross_message_reuse() {
        let mut ledger = Musig2NonceLedger::new();
        let signer = vec![0x02u8; 33];
        let nonce_a = vec![0x11u8; 66];
        let nonce_b = vec![0x22u8; 66];
        let msg_1 = Hash256::from([0xaa; 32]);
        let msg_2 = Hash256::from([0xbb; 32]);

        ledger
            .record_signature(signer.clone(), nonce_a.clone(), msg_1)
            .expect("first signing must succeed");
        // Idempotent replay over identical digest is safe.
        ledger
            .record_signature(signer.clone(), nonce_a.clone(), msg_1)
            .expect("same message replay must succeed");
        // Fresh pubnonce for a new message is safe.
        ledger
            .record_signature(signer.clone(), nonce_b.clone(), msg_2)
            .expect("distinct pubnonce must succeed");
        check_musig2_nonce_registry(ledger.records()).expect("registry must be well-formed");
        assert_eq!(ledger.len(), 2);

        // Reusing `nonce_a` over `msg_2` MUST fail immediately.
        let err = ledger
            .record_signature(signer.clone(), nonce_a.clone(), msg_2)
            .expect_err("reusing pubnonce on distinct message must fail");
        assert!(
            err.to_string().contains("reused pubnonce"),
            "unexpected error: {err}"
        );

        let batch_err = audit_no_musig2_nonce_reuse(&[
            (signer.clone(), nonce_a.clone(), msg_1),
            (signer, nonce_a, msg_2),
        ])
        .expect_err("batch audit must catch nonce reuse");
        assert!(
            batch_err.to_string().contains("reused pubnonce"),
            "unexpected batch error: {batch_err}"
        );
    }

    #[test]
    fn run_report_emits_zero_hit_probes_in_json_and_summary() {
        let coverage = CoverageTracker::default();
        coverage.hit("in_wave_concurrent_chaos_overlapped");
        coverage.hit("global_oracle_failed_op_atomicity_checked");

        let zero_before = coverage.zero_hit_probes();
        assert!(!zero_before.contains(&"in_wave_concurrent_chaos_overlapped"));
        assert!(!zero_before.contains(&"global_oracle_failed_op_atomicity_checked"));
        assert!(zero_before.contains(&"cch_lnd_delayed_reordered_stream_events"));
        assert!(coverage
            .format_zero_hit_summary()
            .starts_with("zero_hit_probes=["));

        let report = super::RunReport {
            scenario: "Random".to_owned(),
            seed: 42,
            trace_digest: "00".to_owned(),
            state_digest: "11".to_owned(),
            faults: Vec::new(),
            coverage: coverage.snapshot_hits(),
            never_gates: coverage.snapshot_never_gates(),
        };
        let json = serde_json::to_value(&report).expect("serialize RunReport");
        let zero_arr = json
            .get("zero_hit_probes")
            .and_then(|v| v.as_array())
            .expect("zero_hit_probes array in JSON report");
        assert!(zero_arr
            .iter()
            .any(|v| v.as_str() == Some("cch_lnd_delayed_reordered_stream_events")));
        assert!(!zero_arr
            .iter()
            .any(|v| v.as_str() == Some("in_wave_concurrent_chaos_overlapped")));
    }

    #[test]
    fn resource_lifecycle_oracle_catches_duplicate_hold_timer_leak() {
        fnn::simulation::run(
            7,
            || Some(1_700_000_000_000),
            || {
                let coverage = CoverageTracker::default();
                coverage.register_default_never_gates();
                let actor_gen1 = ractor::ActorId::Local(101);
                let actor_gen2 = ractor::ActorId::Local(202);
                let payment = Hash256::from([0x11u8; 32]);
                let channel = Hash256::from([0x22u8; 32]);

                // Single arm in gen1 + re-arm after restart in gen2 must pass.
                fnn::simulation::record_hold_timer_armed(actor_gen1, payment, channel, 0);
                fnn::simulation::record_hold_timer_armed(actor_gen2, payment, channel, 0);
                super::ResourceLifecycleOracle::check_duplicate_hold_timers(&coverage)
                    .expect("single arm per actor lifecycle must pass");

                // Second arm within the same actor lifecycle (e.g. periodic CheckChannels leak)
                // must fail closed and trip `never:resource_lifecycle_violation`.
                fnn::simulation::record_hold_timer_armed(actor_gen2, payment, channel, 0);
                let err = super::ResourceLifecycleOracle::check_duplicate_hold_timers(&coverage)
                    .expect_err("duplicate hold timer in same actor lifecycle must fail");
                assert!(
                    err.to_string()
                        .contains("duplicate hold-TLC send_after timer leak"),
                    "unexpected error: {err}"
                );
                assert_eq!(
                    coverage
                        .snapshot_never_gates()
                        .get("never:resource_lifecycle_violation")
                        .copied(),
                    Some(1)
                );
            },
        );
    }

    #[test]
    fn sabotage_lingering_payment_actor_caught_by_resource_lifecycle_oracle() {
        fnn::simulation::run(
            11,
            || Some(1_700_000_000_000),
            || {
                let coverage = CoverageTracker::default();
                coverage.register_default_never_gates();
                let actor = ractor::ActorId::Local(777);
                let skey = fnn::fiber_types::PaymentSessionKey::from(Hash256::from([0x33u8; 32]));
                fnn::simulation::record_payment_actor_started(actor, skey);
                let err = super::ResourceLifecycleOracle::check_live_payment_actors(&coverage)
                    .expect_err("lingering PaymentActor must fail ResourceLifecycleOracle");
                assert!(
                    err.to_string().contains("lingering PaymentActor(s)"),
                    "unexpected error: {err}"
                );
                fnn::simulation::record_payment_actor_stopped(actor);
                super::ResourceLifecycleOracle::check_live_payment_actors(&coverage)
                    .expect("stopped PaymentActor must pass");
            },
        );
    }

    #[test]
    fn resource_limits_catches_sqlite_read_amplification() {
        let mut before = super::ResourceSnapshot::default();
        before.sqlite_read_ops.insert(0, 50);
        let mut after_ok = super::ResourceSnapshot::default();
        after_ok.sqlite_read_ops.insert(0, 150);
        let mut after_amp = super::ResourceSnapshot::default();
        after_amp.sqlite_read_ops.insert(0, 500);

        let limits = super::ResourceLimits {
            max_sqlite_read_ops: Some(100),
            ..Default::default()
        };
        limits
            .check(&before, &after_ok)
            .expect("bounded sqlite_read_ops growth must pass");
        let err = limits
            .check(&before, &after_amp)
            .expect_err("excessive sqlite_read_ops growth must fail");
        assert!(
            err.to_string().contains("sqlite_read_ops_growth=450"),
            "unexpected error: {err}"
        );
    }
}
