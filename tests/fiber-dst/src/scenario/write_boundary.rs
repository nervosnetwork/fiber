//! Deterministic Write-Boundary / Nth-Write Crash Sweep Driver.
//!
//! Runs a clean baseline of a multi-write hold-invoice settlement flow to measure the exact
//! SQLite `xSync` and `xWrite` counts `M`, then deterministically sweeps write boundaries
//! `k` across `1..=min(M, 32)` (or 32 seed-sampled boundaries when `M > 32`), arming
//! `arm_fail_on_sync(k, DiskFault::SyncIo)` (plus a seeded `arm_fail_on_write` `TornWrite`
//! boundary), simulating abrupt power loss at the exact boundary, restarting cleanly, and
//! auditing full consistency, liveness, storage integrity, and conservation oracles.

use std::collections::BTreeSet;

use anyhow::{anyhow, ensure, Context, Result};
use fnn::fiber::channel::ChannelActorStateStore;
use fnn::fiber::{
    ChannelConnectivityState, ChannelState, FiberActorCommand, Hash256, HashAlgorithm,
    PaymentStatus,
};
use fnn::invoice::{CkbInvoiceStatus, InvoiceStore};
use rand::Rng;

use crate::oracle::{
    ConsistencyOracle, Endpoint, HoldDeadlinePreservationOracle, LivenessOracle,
    OnChainConservationOracle, OnionErrorOracle, OpeningRecordOracle, StorageIntegrityOracle,
    WatchtowerWatchSetOracle,
};
use crate::sqlite_vfs::DiskFault;

use super::funding::OpeningFault;
use super::{Driver, FUNDING_AMOUNT, PHASE_TICKS};

const MAX_SYNC_SWEEP_BOUNDARIES: usize = 32;
const SWEEP_PAYMENT_BASE_AMOUNT: u128 = 100 * 100_000_000;

/// Deterministically select up to `limit` 1-based boundaries from `1..=total`.
/// When `total <= limit`, every single boundary `1..=total` is returned exhaustively.
/// When `total > limit`, `limit` distinct boundaries (always including `1` and `total`)
/// are sampled deterministically from `seed`.
pub(crate) fn select_boundaries(seed: u64, total: u64, limit: usize) -> Vec<u64> {
    if total == 0 || limit == 0 {
        return Vec::new();
    }
    if total <= limit as u64 {
        return (1..=total).collect();
    }
    let mut selected = BTreeSet::new();
    selected.insert(1);
    if limit >= 2 {
        selected.insert(total);
    }
    let mut rng = crate::prng::SimPrng::from_seed(seed).fork("write_boundary_select");
    while selected.len() < limit {
        selected.insert(rng.random_range(1..=total));
    }
    selected.into_iter().collect()
}

fn deterministic_payment_material(seed: u64, tag: u64) -> (Hash256, Hash256, u128) {
    let mut rng = crate::prng::SimPrng::from_seed(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ tag)
        .fork("write_boundary_pay");
    let preimage_bytes = rng.random_array::<32>();
    let preimage = Hash256::from(preimage_bytes);
    let payment_hash: Hash256 = HashAlgorithm::CkbHash.hash(preimage).into();
    let jitter = u128::from(rng.random_range(1u64..=50));
    (preimage, payment_hash, SWEEP_PAYMENT_BASE_AMOUNT + jitter)
}

impl Driver {
    /// Execute the deterministic write-boundary crash sweep scenario.
    pub(super) fn write_boundary_sweep(&mut self, seed: u64) -> Result<()> {
        let ch = self
            .open_between(0, 1, FUNDING_AMOUNT, 0, false, OpeningFault::None)?
            .channel;
        let funding = self
            .runtime
            .channel(0, &ch)
            .context("missing opener channel state")?
            .get_funding_transaction_outpoint()
            .context("missing funding outpoint")?;

        // 1. Clean baseline run: measure exact SQLite xSync and xWrite counts for one full
        //    hold-invoice payment + settlement flow on Node 1.
        let (base_preimage, base_hash, base_amount) = deterministic_payment_material(seed, 0);
        let base_invoice = self.create_public_hold_invoice(1, base_amount, base_hash)?;
        let base_before = self.balances(&ch)?;
        self.runtime.disks[1].reset_counters();
        self.send_direct_routed_payment(
            0,
            1,
            funding.clone(),
            base_invoice,
            base_amount,
            base_hash,
        )?;
        self.until(
            "baseline hold TLC committed and invoice Received on Node 1",
            |s| {
                let store = s.runtime.store(1)?;
                let received =
                    store.get_invoice_status(&base_hash) == Some(CkbInvoiceStatus::Received);
                let has_hold = !store.get_payment_hold_tlcs(base_hash).is_empty();
                let committed = s.runtime.channel(1, &ch).is_some_and(|st| {
                    !st.tlc_state.waiting_ack
                        && st
                            .tlc_state
                            .all_tlcs()
                            .any(|tlc| tlc.payment_hash == base_hash)
                });
                Ok((received && has_hold && committed).then_some(()))
            },
        )?;
        // Capture a byte-level snapshot of Node 1's populated SQLite DB (containing the live
        // channel + active received hold TLC) for `migration_write_boundary_sweep` so the
        // `mig_20261121_payment_hash_index` crash sweep genuinely backfills non-empty index rows.
        let populated_hold_snapshot = self.runtime.disks[1]
            .snapshot_disk()
            .map_err(|e| anyhow!("snapshot populated node 1 disk for migration sweep: {e}"))?;
        let mut settle_reply = self.runtime.request(1, |reply| {
            FiberActorCommand::SettleInvoice(base_hash, base_preimage, reply)
        })?;
        self.until("baseline settle invoice", |_| {
            super::receive(&mut settle_reply)?
                .transpose()
                .map_err(|error| anyhow!("{error:?}"))
        })?;
        let base_status = self.finish_payment(&ch, 0, base_hash, base_amount, base_before)?;
        ensure!(
            base_status == PaymentStatus::Success,
            "baseline hold settlement must succeed, got {base_status:?}"
        );
        let baseline_syncs = self.runtime.disks[1].sync_count();
        let baseline_writes = self.runtime.disks[1].write_count();
        ensure!(
            baseline_syncs >= 2,
            "expected multi-sync baseline flow, observed sync_count={baseline_syncs}"
        );
        ensure!(
            baseline_writes >= 2,
            "expected multi-write baseline flow, observed write_count={baseline_writes}"
        );
        self.audit_write_boundary_oracles(base_hash)?;
        self.runtime.note(format_args!(
            "write_boundary baseline completed: sync_count={baseline_syncs} write_count={baseline_writes}"
        ));

        // 2. Deterministic sync-boundary crash sweep across 1..=min(M, 32) (or 32 sampled).
        let sync_boundaries = select_boundaries(seed, baseline_syncs, MAX_SYNC_SWEEP_BOUNDARIES);
        let mut crashed_boundaries = 0u64;
        for (idx, &k) in sync_boundaries.iter().enumerate() {
            let hit = self
                .run_single_write_boundary_probe(
                    seed,
                    &ch,
                    &funding,
                    idx as u64 + 1,
                    BoundaryArm::Sync {
                        nth: k,
                        fault: DiskFault::SyncIo,
                    },
                )
                .with_context(|| format!("sync boundary k={k}/{baseline_syncs}"))?;
            if hit {
                crashed_boundaries += 1;
            }
        }

        // 3. Seeded exact Nth-write TornWrite probe to exercise arm_fail_on_write end-to-end.
        let mut rng = crate::prng::SimPrng::from_seed(seed).fork("write_boundary_torn");
        let write_k = rng.random_range(1..=baseline_writes);
        let torn_hit = self
            .run_single_write_boundary_probe(
                seed,
                &ch,
                &funding,
                1_000 + write_k,
                BoundaryArm::Write {
                    nth: write_k,
                    fault: DiskFault::TornWrite,
                },
            )
            .with_context(|| format!("write boundary w={write_k}/{baseline_writes}"))?;
        if torn_hit {
            crashed_boundaries += 1;
        }

        ensure!(
            crashed_boundaries >= 1,
            "write-boundary sweep must trigger at least one deterministic boundary crash"
        );
        self.coverage.hit("write_boundary_sweep_completed");
        self.migration_write_boundary_sweep(seed, &populated_hold_snapshot)?;
        self.probe(&ch)?;
        self.runtime.note(format_args!(
            "write_boundary sweep passed: sync_boundaries={} crashed_boundaries={crashed_boundaries}",
            sync_boundaries.len()
        ));
        Ok(())
    }

    /// Deterministically crash `open_store_with_migration` at every `xSync` boundary during a
    /// real schema migration (`20261113000001` -> `LATEST_DB_VERSION` backfilling payment-hash
    /// indexes on a populated channel+hold-TLC database), apply reordered pre-fsync dirty-page
    /// power loss, reopen cleanly, and assert all 28-prefix store invariants + payment-hash index
    /// consistency.
    pub(super) fn migration_write_boundary_sweep(
        &mut self,
        seed: u64,
        populated_snapshot: &crate::sqlite_vfs::DiskSnapshot,
    ) -> Result<()> {
        let dir = self.runtime.storage_root.join("migration-write-boundary");
        let (crashed, backfilled_rows) =
            run_migration_write_boundary_sweep_in(&dir, seed, Some(populated_snapshot))?;
        ensure!(
            crashed >= 1,
            "migration_write_boundary_sweep must trigger at least one deterministic xSync crash"
        );
        ensure!(
            backfilled_rows >= 1,
            "migration_write_boundary_sweep must backfill >=1 payment-hash index row on populated DB"
        );
        self.coverage.hit("migration_write_boundary_sweep_completed");
        self.runtime.note(format_args!(
            "migration_write_boundary_sweep passed: crashed_boundaries={crashed} backfilled_rows={backfilled_rows}"
        ));
        Ok(())
    }

    fn run_single_write_boundary_probe(
        &mut self,
        seed: u64,
        ch: &Hash256,
        funding: &ckb_types::packed::OutPoint,
        tag: u64,
        arm: BoundaryArm,
    ) -> Result<bool> {
        let (preimage, payment_hash, amount) = deterministic_payment_material(seed, tag);
        let invoice = self.create_public_hold_invoice(1, amount, payment_hash)?;
        let before = self.balances(ch)?;

        self.runtime.disks[1].reset_counters();
        match arm {
            BoundaryArm::Sync { nth, fault } => {
                self.runtime.disks[1].arm_fail_on_sync(nth, fault);
            }
            BoundaryArm::Write { nth, fault } => {
                self.runtime.disks[1].arm_fail_on_write(nth, fault);
            }
        }

        self.send_direct_routed_payment(0, 1, funding.clone(), invoice, amount, payment_hash)?;

        let mut settle_sent = false;
        let mut fault_hit = false;
        let mut terminal_without_fault = None;
        for _ in 0..PHASE_TICKS {
            if self.runtime.disks[1].hit().is_some() {
                fault_hit = true;
                break;
            }
            if !settle_sent && self.runtime.node_available(1) {
                let ready_to_settle = self.runtime.store(1).ok().is_some_and(|store| {
                    store.get_invoice_status(&payment_hash) == Some(CkbInvoiceStatus::Received)
                        && !store.get_payment_hold_tlcs(payment_hash).is_empty()
                }) && self.runtime.channel(1, ch).is_some_and(|st| {
                    !st.tlc_state.waiting_ack
                        && st
                            .tlc_state
                            .all_tlcs()
                            .any(|tlc| tlc.payment_hash == payment_hash)
                });
                if ready_to_settle {
                    let _ = self.runtime.request(1, |reply| {
                        FiberActorCommand::SettleInvoice(payment_hash, preimage, reply)
                    });
                    settle_sent = true;
                }
            }
            if let Some(status) = self
                .runtime
                .payment_status(0, payment_hash)
                .filter(|st| st.is_final())
            {
                let drained = self.channel_drained(ch);
                if drained {
                    terminal_without_fault = Some(status);
                    break;
                }
            }
            self.step()?;
        }

        let final_status = if fault_hit {
            self.coverage.hit("write_boundary_crash_hit");
            let _ = self.runtime.disks[1]
                .begin_power_loss()
                .map_err(|e| anyhow!(e))?;
            self.runtime.crash(1);
            let _ = self.runtime.disks[1]
                .complete_power_loss()
                .map_err(|e| anyhow!(e))?;
            self.runtime.disks[1].clear();
            for _ in 0..5 {
                self.step()?;
            }
            self.runtime.restart(1);

            self.until("Node 1 restarts and reconnects to Node 0", |s| {
                Ok((s.runtime.node_available(1) && s.runtime.link(0, 1)).then_some(()))
            })?;
            self.wait_online(0, 1, ch)?;
            self.trigger_channel_maintenance([0, 1])?;

            let mut post_restart_settle_sent = false;
            let mut recovered_status = None;
            for _ in 0..PHASE_TICKS {
                if self.runtime.elapsed().as_millis().is_multiple_of(100) {
                    self.trigger_channel_maintenance([0, 1])?;
                }
                if !post_restart_settle_sent && self.runtime.node_available(1) {
                    let needs_settle = self.runtime.store(1).ok().is_some_and(|store| {
                        store.get_invoice_status(&payment_hash) == Some(CkbInvoiceStatus::Received)
                            && !store.get_payment_hold_tlcs(payment_hash).is_empty()
                    });
                    if needs_settle {
                        let _ = self.runtime.request(1, |reply| {
                            FiberActorCommand::SettleInvoice(payment_hash, preimage, reply)
                        });
                        post_restart_settle_sent = true;
                    }
                }
                if let Some(status) = self
                    .runtime
                    .payment_status(0, payment_hash)
                    .filter(|st| st.is_final())
                {
                    if self.channel_drained(ch) {
                        recovered_status = Some(status);
                        break;
                    }
                }
                self.step()?;
            }
            recovered_status.ok_or_else(|| {
                anyhow!("timed out waiting for payment {payment_hash} recovery after {arm:?} crash")
            })?
        } else {
            self.runtime.disks[1].clear();
            terminal_without_fault.ok_or_else(|| {
                anyhow!("timed out waiting for {arm:?} fault or terminal payment {payment_hash}")
            })?
        };

        // Verify strict balance conservation, commitment agreement, and all system oracles.
        self.wait_payment_actor(0)?;
        let mut expected = before;
        if final_status == PaymentStatus::Success {
            expected[0] -= amount;
            expected[1] += amount;
        }
        let actual = self.balances(ch)?;
        ensure!(
            actual == expected,
            "{arm:?}: payment {payment_hash} {final_status:?} expected balances {expected:?}, got {actual:?}"
        );
        let a = self.runtime.channel(0, ch).context("missing A channel")?;
        let b = self.runtime.channel(1, ch).context("missing B channel")?;
        ensure!(
            a.get_remote_balance() == actual[1] && b.get_remote_balance() == actual[0],
            "{arm:?}: remote balances disagree with local balances"
        );
        let a_round = a.get_current_commitment_numbers();
        let b_round = b.get_current_commitment_numbers();
        ensure!(
            a_round.local == b_round.remote && a_round.remote == b_round.local,
            "{arm:?}: commitment numbers disagree: {a_round:?} vs {b_round:?}"
        );
        ensure!(
            a.tlc_state.offered_tlcs.next_tlc_id == b.tlc_state.received_tlcs.next_tlc_id
                && a.tlc_state.received_tlcs.next_tlc_id == b.tlc_state.offered_tlcs.next_tlc_id,
            "{arm:?}: settled TLC cursors disagree"
        );
        self.audit_write_boundary_oracles(payment_hash)?;
        Ok(fault_hit)
    }

    fn channel_drained(&self, ch: &Hash256) -> bool {
        self.runtime.link(0, 1)
            && (0..2).all(|node| {
                self.runtime.channel(node, ch).is_some_and(|state| {
                    state.state == ChannelState::ChannelReady
                        && state.connectivity_state == ChannelConnectivityState::Online
                        && !state.tlc_state.waiting_ack
                        && state.tlc_state.all_tlcs().next().is_none()
                })
            })
    }

    fn audit_write_boundary_oracles(&self, payment_hash: Hash256) -> Result<()> {
        ConsistencyOracle::audit(
            &self.runtime,
            &[(Endpoint::Public(0), Endpoint::Public(1), payment_hash)],
            &[],
        )?;
        StorageIntegrityOracle::audit(&self.runtime)?;
        LivenessOracle::audit_universal(&self.runtime)?;
        OnChainConservationOracle::audit(&self.runtime)?;
        WatchtowerWatchSetOracle::audit(&self.runtime)?;
        OpeningRecordOracle::audit(&self.runtime)?;
        HoldDeadlinePreservationOracle::audit(&self.runtime)?;
        OnionErrorOracle::audit(&self.runtime)?;
        Ok(())
    }
}

#[derive(Clone, Copy, Debug)]
enum BoundaryArm {
    Sync { nth: u64, fault: DiskFault },
    Write { nth: u64, fault: DiskFault },
}

/// Standalone deterministic write-boundary crash sweep over real `open_store_with_migration(...)`
/// from `20261113000001` -> `LATEST_DB_VERSION`, reusable by both live scenarios (with a populated
/// channel/hold-TLC `DiskSnapshot`) and unit tests. Runs inside `allow_faults_for_standalone_disk`
/// so an enclosing `Harness`'s `DriverFaultGuard` never suppresses its VFS faults/counters.
pub(crate) fn run_migration_write_boundary_sweep_in(
    dir: &std::path::Path,
    seed: u64,
    populated_snapshot: Option<&crate::sqlite_vfs::DiskSnapshot>,
) -> Result<(u64, usize)> {
    use fiber_store::migration::{LATEST_DB_VERSION, MIGRATION_VERSION_KEY};
    use fiber_store::StorageBackend as _;
    use fnn::fiber_types::schema::{
        CHANNEL_PAYMENT_HASHES_PREFIX, PAYMENT_HASH_CHANNEL_ID_PREFIX,
    };
    use fnn::simulation;
    use fnn::store::open_store_with_migration;

    crate::sqlite_vfs::allow_faults_for_standalone_disk(|| {
        let disk = crate::sqlite_vfs::SimulatedDisk::new_in_memory(dir)
            .map_err(|e| anyhow!("init migration sweep disk: {e}"))?;
        if let Some(snap) = populated_snapshot {
            let rebased = snap
                .rebased_to(dir)
                .map_err(|e| anyhow!("rebase populated migration snapshot: {e}"))?;
            disk.restore_disk_snapshot(&rebased)
                .map_err(|e| anyhow!("restore populated migration snapshot: {e}"))?;
        }
        {
            // Downgrade DB version to `20261113000001` and strip payment-hash indexes so
            // `mig_20261121_payment_hash_index` performs real index backfill writes.
            let store = open_store_with_migration(
                dir,
                true,
                0,
                Box::new(|_| true),
                Box::new(|_| {}),
            )
            .map_err(|e| anyhow!("seed migration baseline store: {e}"))?;
            store.put(MIGRATION_VERSION_KEY, b"20261113000001");
            for prefix in [PAYMENT_HASH_CHANNEL_ID_PREFIX, CHANNEL_PAYMENT_HASHES_PREFIX] {
                let keys: Vec<Vec<u8>> = store
                    .prefix_iterator(vec![prefix])
                    .map(|(k, _)| k.to_vec())
                    .collect();
                for key in keys {
                    store.delete(key);
                }
            }
        }
        let pre_mig_snapshot = disk
            .snapshot_disk()
            .map_err(|e| anyhow!("snapshot pre-migration disk: {e}"))?;

        // 1. Clean baseline migration to measure exact `xSync` count M and backfilled row count.
        disk.reset_counters();
        let baseline_backfilled = {
            let migrated = open_store_with_migration(
                dir,
                true,
                0,
                Box::new(|_| true),
                Box::new(|_| {}),
            )
            .map_err(|e| anyhow!("baseline migration failed: {e}"))?;
            ensure!(
                migrated.get(MIGRATION_VERSION_KEY).as_deref()
                    == Some(LATEST_DB_VERSION.as_bytes()),
                "baseline migration did not reach LATEST_DB_VERSION"
            );
            simulation::verify_all_store_invariants(&migrated)
                .map_err(|e| anyhow!("baseline migration violated store invariants: {e}"))?;
            simulation::verify_payment_hash_index(&migrated)
                .map_err(|e| anyhow!("baseline migration violated payment-hash index: {e}"))?;
            migrated
                .prefix_iterator(vec![PAYMENT_HASH_CHANNEL_ID_PREFIX])
                .count()
        };
        let total_syncs = disk.sync_count();
        ensure!(
            total_syncs >= 1,
            "expected >=1 xSync during real migration, observed {total_syncs}"
        );

        // 2. Crash at each selected `xSync` boundary (1..=min(M, 16)), apply reordered dirty power
        //    loss, reopen cleanly, and verify idempotent completion + all 28-prefix invariants.
        let boundaries = select_boundaries(seed ^ 0x4D49_4753, total_syncs, 16);
        let mut crashed = 0u64;
        for &k in &boundaries {
            disk.clear();
            disk.restore_disk_snapshot(&pre_mig_snapshot)
                .map_err(|e| anyhow!("restore pre-migration snapshot for k={k}: {e}"))?;
            disk.reset_counters();
            disk.arm_fail_on_sync(k, DiskFault::SyncIo);

            let attempt = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                open_store_with_migration(dir, true, 0, Box::new(|_| true), Box::new(|_| {}))
            }));
            let hit = disk.hit().is_some();
            if hit {
                crashed += 1;
            }
            let _ = disk.begin_power_loss();
            drop(attempt);
            let _ = disk.complete_power_loss_reordered(seed ^ k);
            disk.clear();

            let recovered = open_store_with_migration(
                dir,
                true,
                0,
                Box::new(|_| true),
                Box::new(|_| {}),
            )
            .map_err(|e| anyhow!("post-crash migration recovery failed at k={k}: {e}"))?;
            ensure!(
                recovered.get(MIGRATION_VERSION_KEY).as_deref()
                    == Some(LATEST_DB_VERSION.as_bytes()),
                "post-crash migration recovery at k={k} did not reach LATEST_DB_VERSION"
            );
            simulation::verify_all_store_invariants(&recovered).map_err(|e| {
                anyhow!("post-crash migration at k={k} violated store invariants: {e}")
            })?;
            simulation::verify_payment_hash_index(&recovered).map_err(|e| {
                anyhow!("post-crash migration at k={k} violated payment-hash index: {e}")
            })?;
            let recovered_rows = recovered
                .prefix_iterator(vec![PAYMENT_HASH_CHANNEL_ID_PREFIX])
                .count();
            ensure!(
                recovered_rows == baseline_backfilled,
                "post-crash migration at k={k} backfilled {recovered_rows} != baseline {baseline_backfilled}"
            );
        }
        Ok((crashed, baseline_backfilled))
    })
}

#[cfg(test)]
mod tests {
    use super::{run_migration_write_boundary_sweep_in, select_boundaries};

    #[test]
    fn migration_write_boundary_sweep_survives_every_xsync_crash() {
        let dir = tempfile::tempdir().unwrap();
        let (crashed, _backfilled) =
            run_migration_write_boundary_sweep_in(dir.path(), 777, None).unwrap();
        assert!(crashed >= 1);
    }

    #[test]
    fn select_boundaries_is_exhaustive_when_within_limit_and_deterministic_when_sampled() {
        assert_eq!(select_boundaries(1, 0, 32), Vec::<u64>::new());
        assert_eq!(select_boundaries(1, 5, 32), vec![1, 2, 3, 4, 5]);
        assert_eq!(select_boundaries(1, 32, 32), (1..=32).collect::<Vec<_>>());

        let s1 = select_boundaries(42, 100, 32);
        let s2 = select_boundaries(42, 100, 32);
        assert_eq!(s1, s2);
        assert_eq!(s1.len(), 32);
        assert_eq!(s1.first().copied(), Some(1));
        assert_eq!(s1.last().copied(), Some(100));
        assert!(s1.windows(2).all(|w| w[0] < w[1]));
    }
}
