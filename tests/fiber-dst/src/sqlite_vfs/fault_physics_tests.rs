use fiber_store::{StorageBackend, Store};

use super::{
    deterministic_torn_prefix, BitrotVerificationOutcome, DiskFault, SimulatedDisk,
    WalTornRecoveryOutcome,
};

#[test]
fn wal_torn_write_is_seed_driven_and_recovers_without_silent_divergence() {
    // 1. Verify seed-driven prefix selection is deterministic and covers both WAL header splits
    //    (<= 24 bytes) and mid-frame splits across seeds.
    let mut saw_header_split = false;
    let mut saw_body_split = false;
    for seed in 1..=64u64 {
        let p1 = deterministic_torn_prefix(4120, 32, Some(seed));
        let p2 = deterministic_torn_prefix(4120, 32, Some(seed));
        assert_eq!(p1, p2, "torn prefix must be deterministic for seed {seed}");
        assert!((1..4120).contains(&p1));
        if p1 <= 24 {
            saw_header_split = true;
        } else {
            saw_body_split = true;
        }
    }
    assert!(saw_header_split, "must exercise WAL header tear (<=24B)");
    assert!(saw_body_split, "must exercise WAL frame body tear (>24B)");

    // 2. End-to-end WAL torn write + abrupt power loss + SQLite recovery verification.
    for seed in [42u64, 1337, 9001] {
        let temp = tempfile::tempdir().unwrap();
        let disk = SimulatedDisk::new_in_memory(temp.path()).unwrap();
        {
            let mut store = Store::open_db(temp.path()).unwrap();
            store.set_sync_writes(true);
            store.put(b"base/k0", b"durable-v0");
            store.put(b"base/k1", b"durable-v1");
            // Arm seed-driven WAL-only torn write and attempt an append.
            disk.arm_wal_torn_write(seed);
            let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                store.put(b"torn/k2", [0xCD; 2048]);
            }));
            assert!(
                panicked.is_err(),
                "WAL torn write must fail the uncommitted transaction rather than silently succeeding"
            );
            assert_eq!(disk.hit(), Some(DiskFault::TornWrite));
            assert_eq!(disk.fatal_hit(), Some(DiskFault::TornWrite));
            let _ = disk.begin_power_loss().unwrap();
        }
        // Complete power loss (re-applying the preserved torn WAL tail), then clear fault state.
        let _ = disk.complete_power_loss().unwrap();
        disk.clear();

        let db_path = temp.path().join("data.sqlite");
        let outcome = disk.verify_wal_torn_write_recovery(&db_path).unwrap();
        assert!(
            matches!(
                outcome,
                WalTornRecoveryOutcome::CleanRollback
                    | WalTornRecoveryOutcome::FailClosedDetected(_)
            ),
            "unexpected WAL recovery outcome for seed {seed}: {outcome:?}"
        );

        // Durable committed state MUST remain intact and the torn write MUST NOT silently corrupt.
        if outcome == WalTornRecoveryOutcome::CleanRollback {
            let reopened = Store::open_db(temp.path()).unwrap();
            assert_eq!(
                reopened.get(b"base/k0").as_deref(),
                Some(b"durable-v0".as_slice())
            );
            assert_eq!(
                reopened.get(b"base/k1").as_deref(),
                Some(b"durable-v1".as_slice())
            );
            assert_eq!(reopened.get(b"torn/k2"), None);
        }
    }
}

#[test]
fn silent_page_bitrot_is_seed_driven_persistent_and_fail_closed() {
    let temp = tempfile::tempdir().unwrap();
    let disk = SimulatedDisk::new_in_memory(temp.path()).unwrap();
    {
        let mut store = Store::open_db(temp.path()).unwrap();
        store.set_sync_writes(true);
        for i in 0..48u8 {
            store.put([b'p', i], [i.wrapping_mul(37) ^ 0xA5; 256]);
        }
    }
    let clean_snap = disk.snapshot_disk().unwrap();
    let db_path = temp.path().join("data.sqlite");

    // 1. Same seed reproduces the exact same persistent bitrot coordinate and outcome.
    disk.arm_silent_page_bitrot(2026);
    let outcome_a = disk.verify_silent_bitrot_fail_closed(&db_path).unwrap();
    let coords_a = disk.silent_bitrot_coords();
    assert!(
        !coords_a.is_empty(),
        "SilentBitrot must record at least one persistent bitrot coordinate"
    );
    disk.clear();
    disk.restore_disk_snapshot(&clean_snap).unwrap();

    disk.arm_silent_page_bitrot(2026);
    let outcome_b = disk.verify_silent_bitrot_fail_closed(&db_path).unwrap();
    let coords_b = disk.silent_bitrot_coords();
    assert_eq!(
        coords_a, coords_b,
        "identical bitrot seeds must corrupt the exact same (path, offset, bitmask)"
    );
    assert_eq!(
        outcome_a, outcome_b,
        "identical bitrot seeds must yield identical fail-closed verification outcomes"
    );

    // 2. Across a small deterministic seed sweep, silent bitrot MUST trigger fail-closed
    //    detection (SQLITE_CORRUPT / integrity_check failure) and vary its target coordinate.
    let mut saw_fail_closed = matches!(
        outcome_a,
        BitrotVerificationOutcome::FailClosedDetected { .. }
    );
    let mut saw_distinct_coord = false;
    for seed in 1..=12u64 {
        disk.clear();
        disk.restore_disk_snapshot(&clean_snap).unwrap();
        disk.arm_silent_page_bitrot(seed);
        let outcome = disk.verify_silent_bitrot_fail_closed(&db_path).unwrap();
        let coords = disk.silent_bitrot_coords();
        if coords != coords_a {
            saw_distinct_coord = true;
        }
        if matches!(
            outcome,
            BitrotVerificationOutcome::FailClosedDetected { .. }
        ) {
            saw_fail_closed = true;
        }
    }
    assert!(
        saw_fail_closed,
        "silent page bitrot must trigger fail-closed SQLite corruption detection"
    );
    assert!(
        saw_distinct_coord,
        "different bitrot seeds must target distinct byte/bit coordinates"
    );

    // 3. Restoring clean snapshot recovers healthy state completely.
    disk.clear();
    disk.restore_disk_snapshot(&clean_snap).unwrap();
    let restored = Store::open_db(temp.path()).unwrap();
    assert_eq!(
        restored.get([b'p', 19]).as_deref(),
        Some([19u8.wrapping_mul(37) ^ 0xA5; 256].as_slice())
    );
}

#[test]
fn silent_page_bitrot_fires_even_under_active_driver_fault_guard() {
    let temp = tempfile::tempdir().unwrap();
    let disk = SimulatedDisk::new_in_memory(temp.path()).unwrap();
    {
        let mut store = Store::open_db(temp.path()).unwrap();
        store.set_sync_writes(true);
        for i in 0..24u8 {
            store.put([b'g', i], [i ^ 0x3C; 256]);
        }
    }
    let db_path = temp.path().join("data.sqlite");

    // Simulate the live Harness driver thread where `DriverFaultGuard` is active:
    // `verify_silent_bitrot_fail_closed` MUST still allow bitrot on the standalone scratch disk.
    let outcome = super::with_driver_inspection(|| {
        disk.arm_silent_page_bitrot(300_087);
        disk.verify_silent_bitrot_fail_closed(&db_path)
    })
    .expect("SilentBitrot must fire under active DriverFaultGuard");
    assert_eq!(disk.hit(), Some(DiskFault::SilentBitrot));
    assert!(
        !disk.silent_bitrot_coords().is_empty(),
        "bitrot coordinate must be recorded under DriverFaultGuard"
    );
    assert!(
        matches!(
            outcome,
            BitrotVerificationOutcome::FailClosedDetected { .. }
                | BitrotVerificationOutcome::SilentUndetected { .. }
        ),
        "unexpected bitrot verification outcome: {outcome:?}"
    );
}
