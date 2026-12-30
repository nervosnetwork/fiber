//! Tick-level real-time incremental [`InvariantEngine`] (modeled after TigerBeetle's
//! `state_checker.zig`).
//!
//! Instead of waiting until wave-end or quiescence (where transient mid-flight safety violations
//! may be overwritten or self-healed), `InvariantEngine` audits three core invariant families
//! incrementally on every simulation tick:
//!
//! 1. **Real-Time Conservation (On-Chain + Off-Chain + In-Flight TLC)**:
//!    Whenever a channel persists a `ChannelReady`, `ShuttingDown`, or non-aborted `Closed`
//!    state, verifies `offered_tlcs <= to_local_amount`, `received_tlcs <= to_remote_amount`,
//!    and exact conservation `available_local + available_remote + offered_tlcs + received_tlcs
//!    == funding_amount` (accounting for CKB reserved capacity vs UDT asset rules and V2 funding).
//! 2. **Real-Time `ShadowModel` Monotonicity**:
//!    Tracks per-`(scope, channel_id)` observed [`ChannelState`] and [`CommitmentNumbers`] across
//!    persisted store snapshots, flagging any illegal backward state transition or commitment
//!    number regression immediately.
//! 3. **Real-Time MuSig2 Nonce Uniqueness & Orphan State Detection**:
//!    Audits newly recorded MuSig2 signing events / simulation nonce-reuse hooks on every tick
//!    and checks for orphan `Attempt` / dangling `AttemptChannelIndex` rows whenever a node's
//!    disk version advances.
//!
//! ## Performance & Fault-Injection Hygiene
//! - Unchanged nodes are skipped in O(1) via per-node `(generation, batch_commits)` disk-version
//!   tokens.
//! - All store reads execute under [`crate::sqlite_vfs::DriverFaultGuard`] (which also suppresses
//!   production `sim_mark!` counters) and skip offline, `storage_failed`, or fatally faulted
//!   nodes so `InvariantEngine` never pollutes simulated disk fault counters or triggers armed
//!   faults.
//! - All internal collections use `BTreeMap` / `BTreeSet` for 100% deterministic iteration.

#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{bail, Result};
use ckb_types::prelude::Unpack;
use fnn::fiber::channel::{ChannelActorState, ChannelActorStateStore};
use fnn::fiber::graph::NetworkGraphStateStore;
use fnn::fiber::payment::PaymentSessionExt;
use fnn::fiber::{ChannelState, Hash256};
use fnn::fiber_types::{CloseFlags, CommitmentNumbers, PaymentSessionKey};
use fnn::simulation;
use fnn::store::Store;

use crate::harness::Harness;
use crate::host::NAMES;

use super::shadow::is_legal_channel_transition;
use super::Musig2NonceLedger;

/// Classification of the real-time invariant family that failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum InvariantFamily {
    /// Per-channel on-chain + off-chain + in-flight TLC balance conservation.
    Conservation,
    /// `ChannelState` and `CommitmentNumbers` monotonic forward progression.
    ShadowMonotonicity,
    /// Cryptographic MuSig2 `(signer_key, pubnonce)` non-reuse.
    Musig2NonceUniqueness,
    /// Immediate orphan `Attempt` or dangling `AttemptChannelIndex` detection.
    OrphanState,
}

/// Deterministic record of a single invariant violation detected at a specific tick.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvariantViolation {
    /// Simulation tick (`Harness::step_count`) at which the violation was observed.
    pub tick: u64,
    /// Invariant family that failed.
    pub family: InvariantFamily,
    /// Deterministic scope identifier (e.g. `node:A`, `node:A/tenant:...`, `musig2`).
    pub scope: String,
    /// Human-readable diagnostic detailing the exact violated condition.
    pub message: String,
}

impl std::fmt::Display for InvariantViolation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "InvariantEngine[{:?}] @ tick={} ({}): {}",
            self.family, self.tick, self.scope, self.message
        )
    }
}

/// Per-tick summary produced by [`InvariantEngine::check_tick`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TickInvariantReport {
    /// Simulation tick audited.
    pub tick: u64,
    /// Number of nodes whose disk version advanced and were incrementally audited.
    pub nodes_checked: usize,
    /// Number of live nodes skipped in O(1) because their `(generation, batch_commits)` was unchanged.
    pub nodes_skipped_unchanged: usize,
    /// Number of offline / `storage_failed` / fatally faulted nodes skipped cleanly.
    pub nodes_skipped_unavailable: usize,
    /// Total channel snapshots validated during this tick.
    pub channels_checked: usize,
    /// Number of new MuSig2 nonce reuse violations observed on this tick.
    pub musig2_reuses_observed: usize,
    /// Number of `AttemptChannelIndex` rows inspected on dirty nodes during this tick.
    pub attempt_index_entries_checked: usize,
    /// Any invariant violations detected during this tick (empty when healthy).
    pub violations: Vec<InvariantViolation>,
}

impl TickInvariantReport {
    /// Returns `true` if zero violations were detected on this tick.
    pub fn is_clean(&self) -> bool {
        self.violations.is_empty()
    }

    /// Convert this tick report into `Ok(self)` if clean or an error describing all violations.
    pub fn into_result(self) -> Result<Self> {
        if let Some(first) = self.violations.first() {
            if self.violations.len() == 1 {
                bail!("{first}");
            }
            let joined = self
                .violations
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("; ");
            bail!(
                "InvariantEngine detected {} violations at tick {}: {joined}",
                self.violations.len(),
                self.tick
            );
        }
        Ok(self)
    }
}

/// Deterministic identifier for either a root node store or a hosted LSP tenant namespace.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ChannelScope {
    /// Public simulated node root store.
    Node(usize),
    /// Hosted LSP tenant namespace stored on `lsp_node`.
    HostedTenant { lsp_node: usize, tenant: String },
}

impl ChannelScope {
    fn label(&self) -> String {
        match self {
            Self::Node(node) => {
                let name = NAMES.get(*node).copied().unwrap_or("?");
                format!("node:{name}")
            }
            Self::HostedTenant { lsp_node, tenant } => {
                let name = NAMES.get(*lsp_node).copied().unwrap_or("?");
                format!("node:{name}/tenant:{tenant}")
            }
        }
    }

    fn owns_node(&self, node: usize) -> bool {
        match self {
            Self::Node(n) => *n == node,
            Self::HostedTenant { lsp_node, .. } => *lsp_node == node,
        }
    }
}

/// Compact deterministic snapshot of a channel's persisted state used by [`InvariantEngine`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChannelObservation {
    /// Channel identifier.
    pub channel_id: Hash256,
    /// Current persisted [`ChannelState`].
    pub state: ChannelState,
    /// Current persisted local & remote [`CommitmentNumbers`].
    pub commitment_numbers: CommitmentNumbers,
    /// Persisted `to_local_amount` (includes un-settled offered TLCs).
    pub to_local_amount: u128,
    /// Persisted `to_remote_amount` (includes un-settled received TLCs).
    pub to_remote_amount: u128,
    /// Sum of in-flight offered TLC amounts (`Err` if arithmetic overflowed).
    pub offered_tlc_balance: Option<u128>,
    /// Sum of in-flight received TLC amounts (`Err` if arithmetic overflowed).
    pub received_tlc_balance: Option<u128>,
    /// Confirmed on-chain funding asset amount (CKB capacity minus reserves, or UDT amount),
    /// when the funding outpoint is already confirmed on chain.
    pub confirmed_funding_amount: Option<u128>,
    /// Whether this channel is UDT-funded (affects CKB reserve accounting when checking on-chain).
    pub is_udt: bool,
    /// Reserved CKB amounts on the funding output (local + remote).
    pub total_reserved_ckb: u128,
    /// Confirmed on-chain funding output CKB capacity, if confirmed.
    pub confirmed_funding_ckb_capacity: Option<u128>,
}

impl ChannelObservation {
    /// Build a [`ChannelObservation`] from a persisted [`ChannelActorState`] and optional
    /// on-chain funding output `(ckb_capacity, udt_amount)`.
    pub fn from_actor_state(
        state: &ChannelActorState,
        confirmed_funding_output: Option<(u128, Option<u128>)>,
    ) -> Self {
        let is_udt = state.funding_udt_type_script.is_some();
        let total_reserved_ckb = u128::from(state.local_reserved_ckb_amount)
            .saturating_add(u128::from(state.remote_reserved_ckb_amount));
        let (confirmed_funding_ckb_capacity, confirmed_funding_amount) =
            match confirmed_funding_output {
                Some((ckb_cap, udt_amt)) => {
                    let expected = if is_udt {
                        udt_amt
                    } else {
                        ckb_cap.checked_sub(total_reserved_ckb)
                    };
                    (Some(ckb_cap), expected)
                }
                None => (None, None),
            };
        Self {
            channel_id: state.get_id(),
            state: state.state,
            commitment_numbers: state.get_current_commitment_numbers(),
            to_local_amount: state.get_local_balance(),
            to_remote_amount: state.get_remote_balance(),
            offered_tlc_balance: state.get_offered_tlc_balance().ok(),
            received_tlc_balance: state.get_received_tlc_balance().ok(),
            confirmed_funding_amount,
            is_udt,
            total_reserved_ckb,
            confirmed_funding_ckb_capacity,
        }
    }
}

#[derive(Clone, Debug)]
struct ChannelBaseline {
    last_state: ChannelState,
    high_water_local_commit: u64,
    high_water_remote_commit: u64,
    /// Established total channel funding amount (`to_local + to_remote`) once the channel
    /// reaches an active/closing/non-aborted-closed state.
    funding_amount: Option<u128>,
}

/// Real-time tick-level incremental invariant checker mounted on [`Harness`].
#[derive(Clone, Debug, Default)]
pub struct InvariantEngine {
    /// Last audited `(generation, batch_commits)` per node for O(1) unchanged-node skipping.
    node_disk_versions: BTreeMap<usize, (u64, u64)>,
    /// Per-`(scope, channel_id)` monotonic state & conservation baselines.
    channel_baselines: BTreeMap<(ChannelScope, Hash256), ChannelBaseline>,
    /// Incremental ledger for explicitly recorded MuSig2 signing events.
    musig2_ledger: Musig2NonceLedger,
    /// High-water mark of `fnn::simulation::musig2_nonce_reuses().len()`.
    last_musig2_reuse_count: usize,
    /// Cumulative telemetry counters.
    total_ticks_checked: u64,
    total_nodes_checked: u64,
    total_channels_checked: u64,
    /// Persistent log of all violations observed across the run (never cleared by later heals).
    violations: Vec<InvariantViolation>,
    /// Last tick on which each node's `generation` advanced (restarted), used to allow
    /// asynchronous startup orphan-index cleanup right after a crash-restart.
    node_restart_tick: BTreeMap<usize, u64>,
}

impl InvariantEngine {
    /// Create a fresh [`InvariantEngine`] with empty baselines.
    pub fn new() -> Self {
        Self::default()
    }

    /// Total number of ticks audited via [`Self::check_tick`].
    pub fn total_ticks_checked(&self) -> u64 {
        self.total_ticks_checked
    }

    /// Total number of dirty-node audits executed across all ticks.
    pub fn total_nodes_checked(&self) -> u64 {
        self.total_nodes_checked
    }

    /// Total number of channel state snapshots validated across all ticks.
    pub fn total_channels_checked(&self) -> u64 {
        self.total_channels_checked
    }

    /// All invariant violations recorded so far (in deterministic detection order).
    pub fn violations(&self) -> &[InvariantViolation] {
        &self.violations
    }

    /// Forget tracked baseline for `(node, channel_id)` when a probe intentionally injects an
    /// offline stale-backup or synthetic database mutation on that channel.
    pub fn invalidate_channel(&mut self, node: usize, channel_id: &Hash256) {
        self.channel_baselines
            .retain(|(scope, cid), _| !(scope.owns_node(node) && cid == channel_id));
    }

    /// Forget all tracked baselines and disk-version watermarks for `node` when a probe
    /// intentionally restores a stale `DiskSnapshot` on that node.
    pub fn invalidate_node(&mut self, node: usize) {
        self.node_disk_versions.remove(&node);
        self.channel_baselines
            .retain(|(scope, _), _| !scope.owns_node(node));
    }

    /// Incrementally check all 3 real-time invariant families on the current simulation tick.
    ///
    /// Unchanged nodes (same `(generation, batch_commits)`) are skipped in O(1). Offline,
    /// `storage_failed`, and fatally faulted nodes are skipped without touching their DB handles.
    /// All store reads execute under [`crate::sqlite_vfs::DriverFaultGuard`].
    pub(crate) fn check_tick(&mut self, harness: &Harness) -> Result<TickInvariantReport> {
        let _fault_guard = crate::sqlite_vfs::DriverFaultGuard::new();
        let tick = harness.step_count;
        self.total_ticks_checked = self.total_ticks_checked.saturating_add(1);

        let mut report = TickInvariantReport {
            tick,
            ..TickInvariantReport::default()
        };

        // Family 3a: O(1) real-time check of production MuSig2 nonce reuse hook on every tick.
        let new_reuses = self.collect_simulation_musig2_reuses(tick, &mut report.violations);
        report.musig2_reuses_observed = new_reuses;

        // Collect currently live PaymentActors lazily only if at least one node is dirty.
        let mut live_sessions_cache: Option<BTreeSet<PaymentSessionKey>> = None;

        let node_count = harness.peers.len();
        for node in 0..node_count {
            if !harness.node_available(node) || harness.disks[node].fatal_hit().is_some() {
                report.nodes_skipped_unavailable += 1;
                continue;
            }
            let generation = harness.nodes.borrow()[node].generation;
            let batch_commits = harness.disks[node].batch_commits();
            let version = (generation, batch_commits);
            let prev_version = self.node_disk_versions.get(&node).copied();
            if prev_version == Some(version) {
                report.nodes_skipped_unchanged += 1;
                continue;
            }
            if prev_version.is_some_and(|(prev_gen, _)| generation > prev_gen) {
                self.node_restart_tick.insert(node, tick);
            }
            self.node_disk_versions.insert(node, version);
            report.nodes_checked += 1;
            self.total_nodes_checked = self.total_nodes_checked.saturating_add(1);

            let Ok(store) = harness.store(node) else {
                continue;
            };

            let live_sessions = live_sessions_cache.get_or_insert_with(|| {
                simulation::live_payment_actors()
                    .into_iter()
                    .map(|(_, skey)| skey)
                    .collect()
            });

            self.audit_store_scope(
                harness,
                tick,
                ChannelScope::Node(node),
                &store,
                live_sessions,
                &mut report,
            );

            // Also audit hosted LSP tenant namespaces when the LSP node's disk advances.
            if harness.lsp_node == Some(node) {
                let mut namespaces = store.hosted_tenant_namespaces();
                namespaces.sort_by(|a, b| format!("{a:?}").cmp(&format!("{b:?}")));
                for ns in namespaces {
                    let tenant_store = store.namespaced(ns.clone());
                    let tenant_label = format!("{ns:?}");
                    self.audit_store_scope(
                        harness,
                        tick,
                        ChannelScope::HostedTenant {
                            lsp_node: node,
                            tenant: tenant_label,
                        },
                        &tenant_store,
                        live_sessions,
                        &mut report,
                    );
                }
            }
        }

        if !report.violations.is_empty() {
            self.violations.extend(report.violations.iter().cloned());
        }
        report.into_result()
    }

    fn audit_store_scope(
        &mut self,
        harness: &Harness,
        tick: u64,
        scope: ChannelScope,
        store: &Store,
        live_sessions: &BTreeSet<PaymentSessionKey>,
        report: &mut TickInvariantReport,
    ) {
        let node = match scope {
            ChannelScope::Node(n) | ChannelScope::HostedTenant { lsp_node: n, .. } => n,
        };
        let in_restart_grace = self
            .node_restart_tick
            .get(&node)
            .is_some_and(|&restarted_at| tick.saturating_sub(restarted_at) < 50);
        let mut channels = store.get_all_channel_states();
        channels.sort_unstable_by_key(|c| c.id);
        for ch in &channels {
            let confirmed_output = lookup_confirmed_funding_output(harness, ch);
            let obs = ChannelObservation::from_actor_state(ch, confirmed_output);
            self.check_channel_observation_into(tick, &scope, &obs, &mut report.violations);
            report.channels_checked += 1;
            self.total_channels_checked = self.total_channels_checked.saturating_add(1);
        }

        let scope_label = scope.label();
        let checked = self.check_store_orphan_attempts_into(
            tick,
            &scope_label,
            store,
            live_sessions,
            in_restart_grace,
            &mut report.violations,
        );
        report.attempt_index_entries_checked += checked;
    }

    /// Validate a single channel observation (Family 1: Conservation + Family 2: Monotonicity).
    ///
    /// Suitable both for live tick auditing and direct deterministic unit tests / sabotage proofs.
    pub fn check_channel_observation(
        &mut self,
        tick: u64,
        scope: ChannelScope,
        obs: &ChannelObservation,
    ) -> Result<()> {
        let mut tick_violations = Vec::new();
        self.check_channel_observation_into(tick, &scope, obs, &mut tick_violations);
        if !tick_violations.is_empty() {
            self.violations.extend(tick_violations.iter().cloned());
            let joined = tick_violations
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("; ");
            bail!("{joined}");
        }
        Ok(())
    }

    fn check_channel_observation_into(
        &mut self,
        tick: u64,
        scope: &ChannelScope,
        obs: &ChannelObservation,
        violations: &mut Vec<InvariantViolation>,
    ) {
        let key = (scope.clone(), obs.channel_id);
        let scope_label = scope.label();

        // Family 2: Real-time ShadowModel ChannelState + CommitmentNumbers monotonicity.
        if let Some(prev) = self.channel_baselines.get(&key) {
            if !is_legal_channel_transition(prev.last_state, obs.state) {
                violations.push(InvariantViolation {
                    tick,
                    family: InvariantFamily::ShadowMonotonicity,
                    scope: scope_label.clone(),
                    message: format!(
                        "illegal ChannelState transition on channel {}: {:?} -> {:?}",
                        obs.channel_id, prev.last_state, obs.state
                    ),
                });
            }
            if obs.commitment_numbers.local < prev.high_water_local_commit {
                violations.push(InvariantViolation {
                    tick,
                    family: InvariantFamily::ShadowMonotonicity,
                    scope: scope_label.clone(),
                    message: format!(
                        "local commitment number regressed on channel {}: {} -> {}",
                        obs.channel_id, prev.high_water_local_commit, obs.commitment_numbers.local
                    ),
                });
            }
            if obs.commitment_numbers.remote < prev.high_water_remote_commit {
                violations.push(InvariantViolation {
                    tick,
                    family: InvariantFamily::ShadowMonotonicity,
                    scope: scope_label.clone(),
                    message: format!(
                        "remote commitment number regressed on channel {}: {} -> {}",
                        obs.channel_id,
                        prev.high_water_remote_commit,
                        obs.commitment_numbers.remote
                    ),
                });
            }
        }

        // Family 1: Real-time per-channel balance + in-flight TLC conservation.
        let mut new_funding_baseline = self
            .channel_baselines
            .get(&key)
            .and_then(|b| b.funding_amount);

        if is_conservation_applicable(obs.state) {
            let offered = match obs.offered_tlc_balance {
                Some(v) => v,
                None => {
                    violations.push(InvariantViolation {
                        tick,
                        family: InvariantFamily::Conservation,
                        scope: scope_label.clone(),
                        message: format!(
                            "offered TLC sum overflow on channel {} ({:?})",
                            obs.channel_id, obs.state
                        ),
                    });
                    0
                }
            };
            let received = match obs.received_tlc_balance {
                Some(v) => v,
                None => {
                    violations.push(InvariantViolation {
                        tick,
                        family: InvariantFamily::Conservation,
                        scope: scope_label.clone(),
                        message: format!(
                            "received TLC sum overflow on channel {} ({:?})",
                            obs.channel_id, obs.state
                        ),
                    });
                    0
                }
            };

            let local_avail = obs.to_local_amount.checked_sub(offered);
            if local_avail.is_none() {
                violations.push(InvariantViolation {
                    tick,
                    family: InvariantFamily::Conservation,
                    scope: scope_label.clone(),
                    message: format!(
                        "offered TLC balance ({offered}) exceeds to_local_amount ({}) on channel {} ({:?})",
                        obs.to_local_amount, obs.channel_id, obs.state
                    ),
                });
            }

            let remote_avail = obs.to_remote_amount.checked_sub(received);
            if remote_avail.is_none() {
                violations.push(InvariantViolation {
                    tick,
                    family: InvariantFamily::Conservation,
                    scope: scope_label.clone(),
                    message: format!(
                        "received TLC balance ({received}) exceeds to_remote_amount ({}) on channel {} ({:?})",
                        obs.to_remote_amount, obs.channel_id, obs.state
                    ),
                });
            }

            if let (Some(la), Some(ra)) = (local_avail, remote_avail) {
                let total_offchain = la
                    .checked_add(ra)
                    .and_then(|s| s.checked_add(offered))
                    .and_then(|s| s.checked_add(received));
                let Some(total_offchain) = total_offchain else {
                    violations.push(InvariantViolation {
                        tick,
                        family: InvariantFamily::Conservation,
                        scope: scope_label.clone(),
                        message: format!(
                            "channel balance + in-flight TLC sum overflow on channel {} ({:?})",
                            obs.channel_id, obs.state
                        ),
                    });
                    self.update_channel_baseline(key, obs, new_funding_baseline);
                    return;
                };

                // Cross-check UDT funding output CKB reserve sufficiency when confirmed on chain.
                if obs.is_udt {
                    if let Some(ckb_cap) = obs.confirmed_funding_ckb_capacity {
                        if ckb_cap < obs.total_reserved_ckb {
                            violations.push(InvariantViolation {
                                tick,
                                family: InvariantFamily::Conservation,
                                scope: scope_label.clone(),
                                message: format!(
                                    "UDT channel {} funding CKB capacity ({ckb_cap}) < reserved CKB ({})",
                                    obs.channel_id, obs.total_reserved_ckb
                                ),
                            });
                        }
                    }
                }

                // Cross-check against confirmed on-chain funding asset amount when available.
                if let Some(expected_onchain) = obs.confirmed_funding_amount {
                    if total_offchain != expected_onchain {
                        violations.push(InvariantViolation {
                            tick,
                            family: InvariantFamily::Conservation,
                            scope: scope_label.clone(),
                            message: format!(
                                "conservation mismatch on channel {} ({:?}): local_avail({la}) + remote_avail({ra}) + offered({offered}) + received({received}) = {total_offchain} != onchain_funding({expected_onchain})",
                                obs.channel_id, obs.state
                            ),
                        });
                    }
                    if let Some(prev_funding) = new_funding_baseline {
                        if prev_funding != expected_onchain {
                            violations.push(InvariantViolation {
                                tick,
                                family: InvariantFamily::Conservation,
                                scope: scope_label.clone(),
                                message: format!(
                                    "channel {} baseline funding drifted: baseline({prev_funding}) != onchain_funding({expected_onchain})",
                                    obs.channel_id
                                ),
                            });
                        }
                    } else {
                        new_funding_baseline = Some(expected_onchain);
                    }
                } else if let Some(prev_funding) = new_funding_baseline {
                    if total_offchain != prev_funding {
                        violations.push(InvariantViolation {
                            tick,
                            family: InvariantFamily::Conservation,
                            scope: scope_label.clone(),
                            message: format!(
                                "conservation violation on channel {} ({:?}): local_avail({la}) + remote_avail({ra}) + offered({offered}) + received({received}) = {total_offchain} != baseline_funding({prev_funding})",
                                obs.channel_id, obs.state
                            ),
                        });
                    }
                } else {
                    new_funding_baseline = Some(total_offchain);
                }
            }
        }

        self.update_channel_baseline(key, obs, new_funding_baseline);
    }

    fn update_channel_baseline(
        &mut self,
        key: (ChannelScope, Hash256),
        obs: &ChannelObservation,
        funding_amount: Option<u128>,
    ) {
        let entry = self
            .channel_baselines
            .entry(key)
            .or_insert_with(|| ChannelBaseline {
                last_state: obs.state,
                high_water_local_commit: obs.commitment_numbers.local,
                high_water_remote_commit: obs.commitment_numbers.remote,
                funding_amount,
            });
        entry.last_state = obs.state;
        entry.high_water_local_commit = entry
            .high_water_local_commit
            .max(obs.commitment_numbers.local);
        entry.high_water_remote_commit = entry
            .high_water_remote_commit
            .max(obs.commitment_numbers.remote);
        if entry.funding_amount.is_none() {
            entry.funding_amount = funding_amount;
        }
    }

    /// Record and immediately audit an explicit MuSig2 partial-signing event (Family 3a).
    pub fn check_musig2_event(
        &mut self,
        tick: u64,
        signer_key: impl Into<Vec<u8>>,
        pubnonce: impl Into<Vec<u8>>,
        msg_digest: Hash256,
    ) -> Result<()> {
        if let Err(err) = self
            .musig2_ledger
            .record_signature(signer_key, pubnonce, msg_digest)
        {
            let violation = InvariantViolation {
                tick,
                family: InvariantFamily::Musig2NonceUniqueness,
                scope: "musig2".to_string(),
                message: err.to_string(),
            };
            self.violations.push(violation.clone());
            bail!("{violation}");
        }
        Ok(())
    }

    /// Audit newly recorded production MuSig2 nonce reuse events from `fnn::simulation`.
    pub fn check_musig2_simulation_reuses(&mut self, tick: u64) -> Result<usize> {
        let mut tick_violations = Vec::new();
        let count = self.collect_simulation_musig2_reuses(tick, &mut tick_violations);
        if !tick_violations.is_empty() {
            self.violations.extend(tick_violations.iter().cloned());
            let joined = tick_violations
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("; ");
            bail!("{joined}");
        }
        Ok(count)
    }

    fn collect_simulation_musig2_reuses(
        &mut self,
        tick: u64,
        violations: &mut Vec<InvariantViolation>,
    ) -> usize {
        let reuses = simulation::musig2_nonce_reuses();
        if reuses.len() <= self.last_musig2_reuse_count {
            return 0;
        }
        let newly_observed = reuses.len() - self.last_musig2_reuse_count;
        for (pubnonce, first_digest, second_digest) in &reuses[self.last_musig2_reuse_count..] {
            violations.push(InvariantViolation {
                tick,
                family: InvariantFamily::Musig2NonceUniqueness,
                scope: "musig2:simulation".to_string(),
                message: format!(
                    "MuSig2 pubnonce {} reused across distinct signing contexts ({} != {})",
                    hex::encode(pubnonce),
                    hex::encode(first_digest),
                    hex::encode(second_digest),
                ),
            });
        }
        self.last_musig2_reuse_count = reuses.len();
        newly_observed
    }

    /// Incrementally audit `AttemptChannelIndex` integrity and terminal-session cleanup on `store`
    /// without scanning historical payment sessions (Family 3b).
    pub fn check_store_orphan_attempts(
        &mut self,
        tick: u64,
        scope: &str,
        store: &Store,
        live_sessions: &BTreeSet<PaymentSessionKey>,
    ) -> Result<usize> {
        let mut tick_violations = Vec::new();
        let checked = self.check_store_orphan_attempts_into(
            tick,
            scope,
            store,
            live_sessions,
            false,
            &mut tick_violations,
        );
        if !tick_violations.is_empty() {
            self.violations.extend(tick_violations.iter().cloned());
            let joined = tick_violations
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("; ");
            bail!("{joined}");
        }
        Ok(checked)
    }

    fn check_store_orphan_attempts_into(
        &mut self,
        tick: u64,
        scope: &str,
        store: &Store,
        live_sessions: &BTreeSet<PaymentSessionKey>,
        in_restart_grace: bool,
        violations: &mut Vec<InvariantViolation>,
    ) -> usize {
        let entries = simulation::all_attempt_channel_index_entries(store);
        if entries.is_empty() {
            return 0;
        }
        let checked = entries.len();

        // 1. Every AttemptChannelIndex row must map to an existing Attempt row.
        if let Err(err) = simulation::verify_attempt_channel_index(store) {
            violations.push(InvariantViolation {
                tick,
                family: InvariantFamily::OrphanState,
                scope: scope.to_string(),
                message: format!("orphan AttemptChannelIndex row: {err}"),
            });
        }

        // 2. O(unique indexed sessions) point lookups: every indexed session must exist, and any
        //    terminal session with zero pending work and no live PaymentActor must not retain
        //    dangling AttemptChannelIndex rows.
        let mut seen_sessions: BTreeSet<PaymentSessionKey> = BTreeSet::new();
        for (skey, attempt_id) in entries {
            if !seen_sessions.insert(skey) {
                continue;
            }
            let Some(session) = store.get_payment_session(skey) else {
                violations.push(InvariantViolation {
                    tick,
                    family: InvariantFamily::OrphanState,
                    scope: scope.to_string(),
                    message: format!(
                        "orphan AttemptChannelIndex row ({skey:?}, {attempt_id}) without PaymentSession"
                    ),
                });
                continue;
            };
            if !in_restart_grace
                && session.status.is_final()
                && !live_sessions.contains(&skey)
                && !session.has_pending_payment_work(store)
            {
                violations.push(InvariantViolation {
                    tick,
                    family: InvariantFamily::OrphanState,
                    scope: scope.to_string(),
                    message: format!(
                        "dangling AttemptChannelIndex row ({skey:?}, {attempt_id}) for terminal PaymentSession ({:?}) with no pending work and no live PaymentActor",
                        session.status
                    ),
                });
            }
        }

        checked
    }
}

fn is_conservation_applicable(state: ChannelState) -> bool {
    match state {
        ChannelState::ChannelReady | ChannelState::ShuttingDown(_) => true,
        ChannelState::Closed(flags) => {
            !flags.contains(CloseFlags::FUNDING_ABORTED) && !flags.contains(CloseFlags::ABANDONED)
        }
        _ => false,
    }
}

fn lookup_confirmed_funding_output(
    harness: &Harness,
    state: &ChannelActorState,
) -> Option<(u128, Option<u128>)> {
    let outpoint = state.get_funding_transaction_outpoint()?;
    let tx_hash: Hash256 = outpoint.tx_hash().into();
    let idx: u32 = outpoint.index().unpack();
    let tx = harness.chain.confirmed_transaction(tx_hash)?;
    let output = tx.output(idx as usize)?;
    let ckb_cap = u128::from(Unpack::<u64>::unpack(&output.capacity()));
    let udt_amt = if state.funding_udt_type_script.is_some() {
        let data = tx.outputs_data().get(idx as usize)?;
        let raw = data.raw_data();
        if raw.len() >= 16 {
            let mut buf = [0u8; 16];
            buf.copy_from_slice(&raw[..16]);
            Some(u128::from_le_bytes(buf))
        } else {
            None
        }
    } else {
        None
    };
    Some((ckb_cap, udt_amt))
}
