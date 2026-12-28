//! Hot-path database work-budget oracle (`HotPathWorkBudgetOracle`).
//!
//! Verifies that handling a single hot-path `ChannelActor` message (`PeerMessage`, `AddTlc`,
//! `RemoveTlc`, `CompleteForward`, `ForwardTlcResult`) never performs a full-table
//! `get_channel_states(None)` scan or $O(N_{\text{closed}})$ `get_channel_actor_state` loads.

use std::collections::BTreeMap;

use anyhow::{bail, Result};
use fnn::fiber::channel::ChannelActorStateStore;
use fnn::simulation;
use fnn::store::Store;

use super::CoverageTracker;
use crate::harness::Harness;

/// Minimum number of historical closed channels on a node before linear-scan amplification
/// checks enforce strict $O(1)$ per-message bounds.
const CLOSED_CHANNEL_AMPLIFICATION_THRESHOLD: usize = 20;

/// Maximum `get_channel_actor_state` reads allowed in a single hot-path `ChannelActor`
/// message once historical closed channels reach `CLOSED_CHANNEL_AMPLIFICATION_THRESHOLD`.
/// Batched `RevokeAndAckV2` commitments legitimately settle multiple TLCs per message,
/// while any full-table `get_channel_states(None)` scan is rejected unconditionally (`> 0`).
const MAX_HOT_PATH_CHANNEL_READS_BASE: u64 = 16;

pub(crate) struct HotPathWorkBudgetOracle;

impl HotPathWorkBudgetOracle {
    /// Count historical closed channels across all live nodes and hosted tenant namespaces
    /// (under `MarkSuppressionGuard` so oracle reads never pollute work counters).
    fn max_closed_channels(harness: &Harness) -> usize {
        let _suppress = simulation::MarkSuppressionGuard::new();
        let count_closed = |store: &Store| -> usize {
            store
                .get_channel_states(None)
                .into_iter()
                .filter(|(_, _, st)| st.is_closed())
                .count()
        };
        let mut max_closed = 0usize;
        for node in 0..harness.peers.len() {
            if !harness.node_available(node) {
                continue;
            }
            if let Ok(store) = harness.store(node) {
                max_closed = max_closed.max(count_closed(&store));
            }
        }
        if let Some(lsp_node) = harness.lsp_node {
            if harness.node_available(lsp_node) {
                if let Ok(store) = harness.store(lsp_node) {
                    for ns in store.hosted_tenant_namespaces() {
                        let tstore = store.namespaced(ns);
                        max_closed = max_closed.max(count_closed(&tstore));
                    }
                }
            }
        }
        max_closed
    }

    /// Audit recorded peak hot-path `ChannelActor` DB work against the observed closed-channel
    /// cardinality.
    pub(crate) fn audit(harness: &Harness, coverage: &CoverageTracker) -> Result<()> {
        let max_closed = Self::max_closed_channels(harness);
        let peaks = simulation::peak_hot_path_channel_work();
        Self::audit_peaks(&peaks, max_closed, coverage)
    }

    pub(crate) fn audit_peaks(
        peaks: &BTreeMap<&'static str, (u64, u64)>,
        max_closed_channels: usize,
        coverage: &CoverageTracker,
    ) -> Result<()> {
        if !peaks.is_empty() {
            coverage.hit("global_oracle_work_budget_observed");
        }
        if max_closed_channels >= CLOSED_CHANNEL_AMPLIFICATION_THRESHOLD {
            coverage.hit("global_oracle_work_budget_aged_state");
        }
        for (label, &(full_scans, actor_reads)) in peaks {
            if full_scans > 0 {
                coverage.record_never_violation("never:hot_path_full_store_scan");
                bail!(
                    "HotPathWorkBudgetOracle: hot-path ChannelActor message `{label}` performed \
                     {full_scans} full-table get_channel_states(None) scan(s) \
                     (actor_reads={actor_reads}, max_closed_channels={max_closed_channels})"
                );
            }
            if max_closed_channels >= CLOSED_CHANNEL_AMPLIFICATION_THRESHOLD
                && actor_reads > MAX_HOT_PATH_CHANNEL_READS_BASE
            {
                coverage.record_never_violation("never:hot_path_linear_read_amplification");
                bail!(
                    "HotPathWorkBudgetOracle: hot-path ChannelActor message `{label}` performed \
                     {actor_reads} get_channel_actor_state reads (> O(1) budget \
                     {MAX_HOT_PATH_CHANNEL_READS_BASE}) with {max_closed_channels} historical \
                     closed channels"
                );
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use fnn::fiber::channel::ChannelActorStateStore;
    use fnn::fiber::Hash256;
    use fnn::simulation;

    use super::{CoverageTracker, HotPathWorkBudgetOracle};

    #[test]
    fn sabotage_full_store_scan_in_hot_path_fails_oracle() {
        let mut peaks = BTreeMap::new();
        peaks.insert("ForwardTlcResult", (1, 26));
        let coverage = CoverageTracker::default();
        let err = HotPathWorkBudgetOracle::audit_peaks(&peaks, 25, &coverage)
            .expect_err("full-table scan in ForwardTlcResult must fail HotPathWorkBudgetOracle");
        assert!(
            err.to_string().contains("full-table get_channel_states(None)"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn sabotage_sublinear_excess_actor_reads_fails_o1_budget() {
        // Even 20 reads (< max_closed_channels=50) must trip the O(1) budget (> 16).
        let mut peaks = BTreeMap::new();
        peaks.insert("PeerMessage", (0, 20));
        let coverage = CoverageTracker::default();
        let err = HotPathWorkBudgetOracle::audit_peaks(&peaks, 50, &coverage)
            .expect_err("20 reads must fail O(1) budget even when max_closed_channels=50");
        assert!(
            err.to_string().contains("> O(1) budget"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn sabotage_end_to_end_guard_tracks_per_task_store_scans_and_reads() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = fnn::store::open_store_with_migration(
            dir.path(),
            true,
            fnn::fiber::config::DEFAULT_STORE_CHANNEL_CACHE_CAPACITY,
            Box::new(|_| true),
            Box::new(|_| {}),
        )
        .expect("open store");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio rt");

        simulation::run(
            42,
            || Some(1_700_000_000_000),
            || {
                rt.block_on(async {
                    let store_a = store.clone();
                    let store_b = store.clone();
                    // Task A performs an O(N) full scan + 10 actor reads inside a hot-path guard
                    // across an await point; Task B performs a legitimate scan outside any guard.
                    let task_a = tokio::spawn(async move {
                        let _guard =
                            simulation::HotPathChannelWorkGuard::enter(Some("ForwardTlcResult"));
                        let _ = store_a.get_channel_states(None);
                        tokio::task::yield_now().await;
                        for i in 0u8..10 {
                            let _ = store_a.get_channel_actor_state(&Hash256::from([i; 32]));
                        }
                    });
                    let task_b = tokio::spawn(async move {
                        let _ = store_b.get_channel_states(None);
                        let _ = store_b.get_channel_actor_state(&Hash256::from([0xff; 32]));
                    });
                    task_a.await.expect("task_a");
                    task_b.await.expect("task_b");
                });

                let peaks = simulation::peak_hot_path_channel_work();
                assert_eq!(peaks.get("ForwardTlcResult"), Some(&(1, 10)));
                let coverage = CoverageTracker::default();
                let err = HotPathWorkBudgetOracle::audit_peaks(&peaks, 20, &coverage)
                    .expect_err("real guard + Store scan must fail HotPathWorkBudgetOracle");
                assert!(
                    err.to_string().contains("full-table get_channel_states(None)"),
                    "unexpected error: {err}"
                );
            },
        );
    }

    #[test]
    fn constant_work_in_hot_path_passes_oracle() {
        let mut peaks = BTreeMap::new();
        peaks.insert("PeerMessage", (0, 2));
        peaks.insert("AddTlc", (0, 1));
        let coverage = CoverageTracker::default();
        HotPathWorkBudgetOracle::audit_peaks(&peaks, 50, &coverage)
            .expect("O(1) hot-path work must pass");
    }
}
