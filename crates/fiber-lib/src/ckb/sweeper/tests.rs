use std::collections::HashSet;

use ckb_sdk::traits::{CellCollector, CellCollectorError, CellQueryOptions, LiveCell};
use ckb_types::{
    bytes::Bytes,
    core::{Capacity, TransactionView},
    packed::{CellDep, CellOutput, OutPoint, Script, Transaction},
    prelude::*,
};
use fiber_types::Hash256;
use secp256k1::SecretKey;

use super::{
    build_cpfp_child_tx, compute_next_child_fee, find_bumpable_output, BumpTarget, ChildBumpState,
    ExtraFeeInput, SweeperStore,
};
use crate::ckb::signer::LocalSigner;

#[derive(Clone)]
struct MockCellCollector {
    cells: Vec<LiveCell>,
    locked: HashSet<OutPoint>,
    collect_calls: usize,
}

impl MockCellCollector {
    fn new(cells: Vec<LiveCell>) -> Self {
        Self {
            cells,
            locked: HashSet::new(),
            collect_calls: 0,
        }
    }
}

#[async_trait::async_trait]
impl CellCollector for MockCellCollector {
    async fn collect_live_cells_async(
        &mut self,
        query: &CellQueryOptions,
        apply_changes: bool,
    ) -> Result<(Vec<LiveCell>, u64), CellCollectorError> {
        self.collect_calls += 1;
        let mut collected = Vec::new();
        let mut total = 0u64;
        for cell in &self.cells {
            if self.locked.contains(&cell.out_point) {
                continue;
            }
            if cell.output.lock() != query.primary_script {
                continue;
            }
            let cap: u64 = cell.output.capacity().unpack();
            total = total.saturating_add(cap);
            if apply_changes {
                self.locked.insert(cell.out_point.clone());
            }
            collected.push(cell.clone());
            if total >= query.min_total_capacity {
                break;
            }
        }
        Ok((collected, total))
    }

    fn lock_cell(
        &mut self,
        out_point: OutPoint,
        _tip_block_num: u64,
    ) -> Result<(), CellCollectorError> {
        self.locked.insert(out_point);
        Ok(())
    }

    fn apply_tx(
        &mut self,
        _tx: ckb_types::packed::Transaction,
        _tip_block_num: u64,
    ) -> Result<(), CellCollectorError> {
        Ok(())
    }

    fn reset(&mut self) {
        self.locked.clear();
    }
}

fn test_lock(arg: u8) -> Script {
    Script::new_builder()
        .code_hash([0x11; 32].pack())
        .hash_type(ckb_types::core::ScriptHashType::Type)
        .args(Bytes::from(vec![arg; 20]).pack())
        .build()
}

fn test_signer_and_lock() -> (LocalSigner, Script) {
    let sk = SecretKey::from_slice(&[7u8; 32]).expect("valid secret key");
    let signer = LocalSigner::new(sk);
    let lock = Script::new_builder()
        .code_hash([0x9b; 32].pack())
        .hash_type(ckb_types::core::ScriptHashType::Type)
        .args(Bytes::from(signer.pubkey_hash().to_vec()).pack())
        .build();
    (signer, lock)
}

#[test]
fn compute_next_child_fee_initial_cpfp_and_rbf_and_cap() {
    // Parent: 600B, fee 600 (1000 sh/KB). Child: 300B. Bump +20% -> target 1200 sh/KB.
    // Total pkg size = 900B -> target_total_fee = ceil(1200 * 900 / 1000) = 1080.
    // Needed child fee = 1080 - 600 = 480 (>= min standalone 300).
    let fee1 = compute_next_child_fee(600, 600, 300, None, None, 1000, 20, 100_000)
        .expect("initial CPFP fee");
    assert_eq!(fee1, 480);

    // Second bump (RBF): prev child (480, 300B) -> cur_pkg_rate = 1200 sh/KB.
    // +20% -> 1440 sh/KB -> target_total = ceil(1440 * 900 / 1000) = 1296 -> needed = 696.
    // Suppose CKB get_transaction returned min_replace_fee = 930 (> 696): must honor 930!
    let fee2 = compute_next_child_fee(
        600,
        600,
        300,
        Some((480, 300)),
        Some(930),
        1000,
        20,
        100_000,
    )
    .expect("RBF fee honoring min_replace_fee");
    assert_eq!(fee2, 930);

    // Cap reached: cur_pkg_rate already at max_fee_rate -> None.
    let at_cap =
        compute_next_child_fee(600, 600, 300, Some((89_400, 300)), None, 1000, 20, 100_000);
    assert_eq!(at_cap, None);

    // min_replace_fee exceeds max_fee_rate budget -> None (never violate hard cap).
    let mrf_over_cap = compute_next_child_fee(
        600,
        600,
        300,
        Some((480, 300)),
        Some(100_000),
        1000,
        20,
        10_000,
    );
    assert_eq!(mrf_over_cap, None);
}

#[test]
fn find_bumpable_output_picks_largest_local_pure_ckb_output() {
    let local_lock = test_lock(0xAA);
    let peer_lock = test_lock(0xBB);
    let udt_type = test_lock(0xCC);

    let tx: TransactionView = Transaction::default()
        .as_advanced_builder()
        // 0: peer output (ignored)
        .output(
            CellOutput::new_builder()
                .lock(peer_lock)
                .capacity(500_0000_0000u64)
                .build(),
        )
        .output_data(Bytes::default().pack())
        // 1: local UDT output (ignored because type_ is Some)
        .output(
            CellOutput::new_builder()
                .lock(local_lock.clone())
                .type_(Some(udt_type).pack())
                .capacity(400_0000_0000u64)
                .build(),
        )
        .output_data(Bytes::from(vec![1u8; 16]).pack())
        // 2: smaller local pure-CKB output
        .output(
            CellOutput::new_builder()
                .lock(local_lock.clone())
                .capacity(100_0000_0000u64)
                .build(),
        )
        .output_data(Bytes::default().pack())
        // 3: larger local pure-CKB output (should be picked!)
        .output(
            CellOutput::new_builder()
                .lock(local_lock.clone())
                .capacity(250_0000_0000u64)
                .build(),
        )
        .output_data(Bytes::default().pack())
        .build();

    assert_eq!(
        find_bumpable_output(&tx, &local_lock),
        Some((3, 250_0000_0000u64))
    );

    // Transaction with no local pure-CKB output (e.g. V2 commitment tx) -> None
    let commitment_like: TransactionView = Transaction::default()
        .as_advanced_builder()
        .output(
            CellOutput::new_builder()
                .lock(test_lock(0xDD))
                .capacity(200_0000_0000u64)
                .build(),
        )
        .output_data(Bytes::default().pack())
        .build();
    assert_eq!(find_bumpable_output(&commitment_like, &local_lock), None);
}

#[tokio::test]
async fn build_cpfp_child_tx_self_funded_and_extra_cell_reuse() {
    let (signer, lock) = test_signer_and_lock();
    let min_change = CellOutput::new_builder()
        .lock(lock.clone())
        .build()
        .occupied_capacity(Capacity::shannons(0))
        .unwrap()
        .as_u64();

    // Case 1: self-funded when bump_output_capacity has plenty of excess above 61 CKB.
    let target = BumpTarget {
        parent_tx_hash: Hash256::from([0x22; 32]),
        parent_size: 600,
        parent_fee: Some(600),
        bump_output_index: 1,
        bump_output_capacity: min_change + 10_000_000,
        tracked_input: None,
        is_revocation: false,
        registered_at_ms: 1_000,
        bump_count: 0,
        current_child: None,
    };
    let mut collector = MockCellCollector::new(vec![]);
    let built = build_cpfp_child_tx(
        &target,
        600,
        None,
        1000,
        20,
        100_000,
        &lock,
        vec![CellDep::default()],
        &signer,
        &mut collector,
        &[],
        None,
    )
    .await
    .expect("build self-funded CPFP child")
    .expect("child tx built");

    assert_eq!(built.tx.inputs().len(), 1);
    assert!(built.extra_fee_inputs.is_empty());
    assert_eq!(collector.collect_calls, 0);
    let out_cap: u64 = built.tx.output(0).unwrap().capacity().unpack();
    assert_eq!(out_cap, target.bump_output_capacity - built.fee);

    // Case 2: tight bump_output_capacity (exact 61 CKB) pulls 1 extra cell, then RBF reuses it!
    let extra_outpoint = OutPoint::new([0x33; 32].pack(), 0);
    let extra_cell = LiveCell {
        output: CellOutput::new_builder()
            .lock(lock.clone())
            .capacity(min_change + 50_000)
            .build(),
        output_data: Bytes::default(),
        out_point: extra_outpoint.clone(),
        block_number: 1,
        tx_index: 0,
    };
    let mut collector2 = MockCellCollector::new(vec![extra_cell]);
    let mut tight_target = target.clone();
    tight_target.bump_output_capacity = min_change;

    let built1 = build_cpfp_child_tx(
        &tight_target,
        600,
        None,
        1000,
        20,
        100_000,
        &lock,
        vec![CellDep::default()],
        &signer,
        &mut collector2,
        &[],
        None,
    )
    .await
    .expect("build topped-up CPFP child")
    .expect("child tx built");

    assert_eq!(built1.tx.inputs().len(), 2);
    assert_eq!(built1.extra_fee_inputs.len(), 1);
    assert_eq!(built1.newly_picked_inputs, vec![extra_outpoint.clone()]);
    assert_eq!(collector2.collect_calls, 1);

    // Simulate RBF replacement: pass `built1.extra_fee_inputs` as reusable_extra_inputs.
    tight_target.current_child = Some(ChildBumpState {
        tx_hash: built1.tx.hash().into(),
        fee: built1.fee,
        size: built1.size,
        extra_fee_inputs: built1.extra_fee_inputs.clone(),
        sent_at_ms: 2_000,
    });
    let built2 = build_cpfp_child_tx(
        &tight_target,
        600,
        Some(built1.fee + 500),
        1000,
        20,
        100_000,
        &lock,
        vec![CellDep::default()],
        &signer,
        &mut collector2,
        &built1.extra_fee_inputs,
        None,
    )
    .await
    .expect("build RBF replacement CPFP child")
    .expect("child v2 built");

    assert_eq!(built2.tx.inputs().len(), 2);
    assert!(built2.newly_picked_inputs.is_empty());
    assert_eq!(collector2.collect_calls, 1); // did NOT touch collector again!
    assert!(built2.fee >= built1.fee + 500);
    assert_ne!(built2.tx.hash(), built1.tx.hash());
}

#[test]
fn sweeper_store_persists_and_recovers_bump_targets() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = crate::store::open_store(dir.path()).expect("open store");

    let parent_hash = Hash256::from([0x44; 32]);
    let tracked_op = OutPoint::new([0x55; 32].pack(), 0);
    let target = BumpTarget {
        parent_tx_hash: parent_hash,
        parent_size: 650,
        parent_fee: Some(1_000),
        bump_output_index: 1,
        bump_output_capacity: 100_0000_0000,
        tracked_input: Some((Hash256::from([0x55; 32]), 0)),
        is_revocation: true,
        registered_at_ms: 123_456,
        bump_count: 1,
        current_child: Some(ChildBumpState {
            tx_hash: Hash256::from([0x66; 32]),
            fee: 2_500,
            size: 320,
            extra_fee_inputs: vec![ExtraFeeInput {
                tx_hash: Hash256::from([0x77; 32]),
                index: 2,
                capacity: 61_0000_0000,
            }],
            sent_at_ms: 124_000,
        }),
    };

    store.insert_bump_target(target.clone());
    assert_eq!(store.get_bump_target(&parent_hash), Some(target.clone()));
    assert_eq!(
        store.find_bump_targets_by_tracked_input(&tracked_op),
        vec![target.clone()]
    );
    assert_eq!(store.get_all_bump_targets(), vec![target]);

    // Ensure deletion cleans up completely.
    store.delete_bump_target(&parent_hash);
    assert_eq!(store.get_bump_target(&parent_hash), None);
    assert!(store
        .find_bump_targets_by_tracked_input(&tracked_op)
        .is_empty());
    assert!(store.get_all_bump_targets().is_empty());
}

#[test]
fn sweeper_store_skips_unreadable_bump_target_records_on_load() {
    use fiber_store::{BatchWriter, StorageBackend};

    let dir = tempfile::tempdir().expect("tempdir");
    let store = crate::store::open_store(dir.path()).expect("open store");

    let valid_target = BumpTarget {
        parent_tx_hash: Hash256::from([0x88; 32]),
        parent_size: 500,
        parent_fee: Some(500),
        bump_output_index: 0,
        bump_output_capacity: 100_0000_0000,
        tracked_input: None,
        is_revocation: false,
        registered_at_ms: 10_000,
        bump_count: 0,
        current_child: None,
    };
    store.insert_bump_target(valid_target.clone());

    // Inject a corrupt record under SWEEPER_BUMP_TARGET_PREFIX.
    let bad_hash = Hash256::from([0x99; 32]);
    let bad_key = [
        &[crate::fiber_types::schema::SWEEPER_BUMP_TARGET_PREFIX],
        bad_hash.as_ref(),
    ]
    .concat();
    let mut batch = store.batch();
    batch.put(bad_key, vec![0xFF, 0x00, 0xAB]);
    batch.commit();

    // Loading targets must skip the corrupt entry instead of panicking startup.
    assert_eq!(store.get_all_bump_targets(), vec![valid_target]);
    assert!(store.get_bump_target(&bad_hash).is_none());
}

#[test]
fn verify_extra_fee_input_cell_rejects_inconsistent_or_non_pure_ckb_cells() {
    use super::verify_extra_fee_input_cell;

    let local_lock = Script::new_builder().args([0x11u8; 20].pack()).build();
    let foreign_lock = Script::new_builder().args([0x22u8; 20].pack()).build();
    let expected = ExtraFeeInput {
        tx_hash: Hash256::from([0xAA; 32]),
        index: 0,
        capacity: 100_0000_0000,
    };
    let valid_output = CellOutput::new_builder()
        .lock(local_lock.clone())
        .capacity(100_0000_0000u64)
        .build();

    assert_eq!(
        verify_extra_fee_input_cell(
            &expected,
            &local_lock,
            "live",
            Some(&valid_output),
            Some(&[])
        )
        .unwrap(),
        100_0000_0000
    );
    // Capacity mismatch (understated indexer capacity would overpay fee on-chain).
    let larger_output = valid_output
        .clone()
        .as_builder()
        .capacity(200_0000_0000u64)
        .build();
    assert!(verify_extra_fee_input_cell(
        &expected,
        &local_lock,
        "live",
        Some(&larger_output),
        Some(&[])
    )
    .is_err());
    // Non-live, foreign lock, typed cell, or non-empty data must all be rejected.
    assert!(verify_extra_fee_input_cell(
        &expected,
        &local_lock,
        "unknown",
        Some(&valid_output),
        Some(&[])
    )
    .is_err());
    let foreign_output = valid_output.clone().as_builder().lock(foreign_lock).build();
    assert!(verify_extra_fee_input_cell(
        &expected,
        &local_lock,
        "live",
        Some(&foreign_output),
        Some(&[])
    )
    .is_err());
    let typed_output = valid_output
        .clone()
        .as_builder()
        .type_(Some(Script::default()).pack())
        .build();
    assert!(verify_extra_fee_input_cell(
        &expected,
        &local_lock,
        "live",
        Some(&typed_output),
        Some(&[])
    )
    .is_err());
    assert!(verify_extra_fee_input_cell(
        &expected,
        &local_lock,
        "live",
        Some(&valid_output),
        Some(&[1, 2, 3]),
    )
    .is_err());
}

#[test]
fn failed_child_broadcast_rollback_keeps_ambiguous_or_accepted_children() {
    use super::should_rollback_failed_child_broadcast;
    use ckb_jsonrpc_types::Status;

    assert!(should_rollback_failed_child_broadcast(Ok(None)));
    assert!(should_rollback_failed_child_broadcast(Ok(Some(
        Status::Rejected
    ))));
    assert!(should_rollback_failed_child_broadcast(Ok(Some(
        Status::Unknown
    ))));

    assert!(!should_rollback_failed_child_broadcast(Ok(Some(
        Status::Pending
    ))));
    assert!(!should_rollback_failed_child_broadcast(Ok(Some(
        Status::Proposed
    ))));
    assert!(!should_rollback_failed_child_broadcast(Ok(Some(
        Status::Committed
    ))));
    assert!(!should_rollback_failed_child_broadcast(Err(())));
}

#[tokio::test]
async fn build_cpfp_child_tx_releases_newly_picked_cells_on_insufficient_capacity() {
    use crate::ckb::held_cells::{self, PoolCheck, Taker, TakingCollector};

    let _guard = held_cells::TEST_SERIAL.lock().await;
    let (signer, lock) = test_signer_and_lock();
    let min_change = CellOutput::new_builder()
        .lock(lock.clone())
        .build()
        .occupied_capacity(Capacity::shannons(0))
        .unwrap()
        .as_u64();

    let reusable_outpoint = OutPoint::new([0xA1; 32].pack(), 0);
    let extra_outpoint = OutPoint::new([0xA2; 32].pack(), 0);
    let now_ms = crate::now_timestamp_as_millis_u64();

    // Pre-hold a reusable input belonging to an existing mempool child.
    held_cells::hold_for_sweeper([reusable_outpoint.clone()], now_ms);

    let reusable_extra = ExtraFeeInput {
        tx_hash: Hash256::from([0xA1; 32]),
        index: 0,
        capacity: min_change,
    };
    let extra_cell = LiveCell {
        output: CellOutput::new_builder()
            .lock(lock.clone())
            .capacity(min_change)
            .build(),
        output_data: Bytes::default(),
        out_point: extra_outpoint.clone(),
        block_number: 1,
        tx_index: 0,
    };

    let target = BumpTarget {
        parent_tx_hash: Hash256::from([0xA0; 32]),
        parent_size: 600,
        parent_fee: Some(600),
        bump_output_index: 0,
        bump_output_capacity: min_change,
        tracked_input: None,
        is_revocation: false,
        registered_at_ms: 1_000,
        bump_count: 1,
        current_child: Some(ChildBumpState {
            tx_hash: Hash256::from([0xA3; 32]),
            fee: 1_000,
            size: 320,
            extra_fee_inputs: vec![reusable_extra.clone()],
            sent_at_ms: 2_000,
        }),
    };

    let mut collector = TakingCollector::with_pool(
        MockCellCollector::new(vec![extra_cell]),
        Taker::Sweeper,
        PoolCheck::Spent(HashSet::new()),
    );

    // Require a replacement fee larger than total available capacity (bump + reusable + extra - min_change)
    // so round 0 picks `extra_outpoint` and round 1 fails with insufficient local wallet capacity.
    let err = match build_cpfp_child_tx(
        &target,
        600,
        Some(min_change * 3),
        1_000,
        20,
        10_000_000_000_000,
        &lock,
        vec![CellDep::default()],
        &signer,
        &mut collector,
        &[reusable_extra],
        None,
    )
    .await
    {
        Err(err) => err,
        Ok(_) => panic!("insufficient fee cells should fail the build"),
    };
    assert!(
        err.to_string()
            .contains("insufficient local wallet capacity"),
        "unexpected error: {err:#}"
    );

    // The newly picked cell must be immediately available to Funding again,
    // while the pre-existing reusable input remains held by the sweeper.
    let holder = held_cells::new_holder();
    let (taken, refused) = held_cells::take(
        vec![extra_outpoint.clone(), reusable_outpoint.clone()],
        &HashSet::new(),
        Taker::Funding(holder),
        now_ms,
    );
    assert_eq!(taken, vec![extra_outpoint]);
    assert_eq!(refused, vec![reusable_outpoint.clone()]);

    held_cells::hold_funding(holder, vec![]);
    held_cells::release_for_sweeper([reusable_outpoint]);
}

#[tokio::test]
async fn build_cpfp_child_tx_releases_newly_picked_cells_when_subsequent_round_fails() {
    use crate::ckb::held_cells::{self, PoolCheck, Taker, TakingCollector};

    #[derive(Clone)]
    struct FailOnSecondCollect {
        inner: MockCellCollector,
    }

    #[async_trait::async_trait]
    impl CellCollector for FailOnSecondCollect {
        async fn collect_live_cells_async(
            &mut self,
            query: &CellQueryOptions,
            apply_changes: bool,
        ) -> Result<(Vec<LiveCell>, u64), CellCollectorError> {
            if self.inner.collect_calls >= 1 {
                return Err(CellCollectorError::Other(anyhow::anyhow!(
                    "injected indexer failure"
                )));
            }
            self.inner
                .collect_live_cells_async(query, apply_changes)
                .await
        }

        fn lock_cell(
            &mut self,
            out_point: OutPoint,
            tip_block_num: u64,
        ) -> Result<(), CellCollectorError> {
            self.inner.lock_cell(out_point, tip_block_num)
        }

        fn apply_tx(
            &mut self,
            tx: Transaction,
            tip_block_num: u64,
        ) -> Result<(), CellCollectorError> {
            self.inner.apply_tx(tx, tip_block_num)
        }

        fn reset(&mut self) {
            self.inner.reset();
        }
    }

    let _guard = held_cells::TEST_SERIAL.lock().await;
    let (signer, lock) = test_signer_and_lock();
    let min_change = CellOutput::new_builder()
        .lock(lock.clone())
        .build()
        .occupied_capacity(Capacity::shannons(0))
        .unwrap()
        .as_u64();

    let extra_outpoint = OutPoint::new([0xB2; 32].pack(), 0);
    let extra_cell = LiveCell {
        output: CellOutput::new_builder()
            .lock(lock.clone())
            .capacity(min_change)
            .build(),
        output_data: Bytes::default(),
        out_point: extra_outpoint.clone(),
        block_number: 1,
        tx_index: 0,
    };

    let target = BumpTarget {
        parent_tx_hash: Hash256::from([0xB0; 32]),
        parent_size: 600,
        parent_fee: Some(600),
        bump_output_index: 0,
        bump_output_capacity: min_change,
        tracked_input: None,
        is_revocation: false,
        registered_at_ms: 1_000,
        bump_count: 0,
        current_child: None,
    };

    let mut collector = TakingCollector::with_pool(
        FailOnSecondCollect {
            inner: MockCellCollector::new(vec![extra_cell]),
        },
        Taker::Sweeper,
        PoolCheck::Spent(HashSet::new()),
    );

    let err = match build_cpfp_child_tx(
        &target,
        600,
        Some(min_change * 2),
        1_000,
        20,
        10_000_000_000_000,
        &lock,
        vec![CellDep::default()],
        &signer,
        &mut collector,
        &[],
        None,
    )
    .await
    {
        Err(err) => err,
        Ok(_) => panic!("second collection round failure should fail the build"),
    };
    assert!(
        err.to_string().contains("injected indexer failure"),
        "unexpected error: {err:#}"
    );

    let holder = held_cells::new_holder();
    let now_ms = crate::now_timestamp_as_millis_u64();
    let (taken, refused) = held_cells::take(
        vec![extra_outpoint.clone()],
        &HashSet::new(),
        Taker::Funding(holder),
        now_ms,
    );
    assert_eq!(taken, vec![extra_outpoint]);
    assert!(refused.is_empty());
    held_cells::hold_funding(holder, vec![]);
}
