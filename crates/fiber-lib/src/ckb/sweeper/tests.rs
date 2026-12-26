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
    let fee1 = compute_next_child_fee(600, 600, 300, None, None, 1000, 1500, 20, 100_000)
        .expect("initial CPFP fee");
    assert_eq!(fee1, 480);

    // Second bump (RBF): prev child (480, 300B) -> cur_pkg_rate = 1200 sh/KB.
    // +20% -> 1440 sh/KB -> target_total = ceil(1440 * 900 / 1000) = 1296 -> target_child = 696.
    // Local RBF floor = max(floor(480*300/300)+1, 480 + ceil(1500*300/1000)) = 930.
    // Unpinned CKB min_replace_fee = 930 is honored.
    let fee2 = compute_next_child_fee(
        600,
        600,
        300,
        Some((480, 300)),
        Some(930),
        1000,
        1500,
        20,
        100_000,
    )
    .expect("RBF fee honoring unpinned min_replace_fee");
    assert_eq!(fee2, 930);

    // Cap reached: cur_pkg_rate already at max_fee_rate -> None.
    let at_cap = compute_next_child_fee(
        600,
        600,
        300,
        Some((89_400, 300)),
        None,
        1000,
        1500,
        20,
        100_000,
    );
    assert_eq!(at_cap, None);

    // min_replace_fee exceeds max_fee_rate budget -> None (never violate hard cap).
    let mrf_over_cap = compute_next_child_fee(
        600,
        600,
        300,
        Some((480, 300)),
        Some(100_000),
        1000,
        1500,
        20,
        10_000,
    );
    assert_eq!(mrf_over_cap, None);
}

#[test]
fn compute_next_child_fee_uses_min_rbf_rate_and_skips_when_rbf_disabled() {
    use super::{compute_next_child_fee_decision, resolve_pool_fee_rates, ChildFeeDecision};

    // Default CKB pool parameters: min_pool_fee_rate = 1_000, min_rbf_rate = 1_500.
    // Case 1: Same-size RBF with min_replace_fee = Some(930) (480 + ceil(1500 * 300 / 1000)).
    // Using min_pool_fee_rate (1_000) would cap step_budget at 781 and falsely classify 930 as Pinned.
    assert_eq!(
        compute_next_child_fee_decision(
            600,
            600,
            300,
            Some((480, 300)),
            Some(930),
            1_000,
            1_500,
            20,
            100_000,
        ),
        ChildFeeDecision::Fee(930)
    );

    // Case 2: Size growth 300 -> 344 must scale incremental relay fee by min_rbf_rate (1_500):
    // extra_relay = ceil(1500 * 44 / 1000) = 66 -> 930 + 66 = 996 (not 930 + 44 = 974).
    let grown_decision = compute_next_child_fee_decision(
        600,
        600,
        344,
        Some((480, 300)),
        Some(930),
        1_000,
        1_500,
        20,
        100_000,
    );
    match grown_decision {
        ChildFeeDecision::Fee(fee) => assert!(
            fee >= 996,
            "expected size-grown RBF fee >= 996 under min_rbf_rate=1500, got {fee}"
        ),
        other => panic!("expected ChildFeeDecision::Fee(>= 996), got {other:?}"),
    }

    // Case 3: Status::Proposed (min_replace_fee = None) still enforces min_rbf_rate floor >= 930.
    let proposed_decision = compute_next_child_fee_decision(
        600,
        600,
        300,
        Some((480, 300)),
        None,
        1_000,
        1_500,
        20,
        100_000,
    );
    match proposed_decision {
        ChildFeeDecision::Fee(fee) => assert!(
            fee >= 930,
            "expected Proposed RBF fee >= 930 under min_rbf_rate=1500, got {fee}"
        ),
        other => panic!("expected ChildFeeDecision::Fee(>= 930), got {other:?}"),
    }

    // Case 4: RBF disabled on CKB node (min_rbf_rate <= min_pool_fee_rate):
    // replacing prev_child must be skipped as RbfDisabled, while initial CPFP (prev_child = None)
    // still succeeds using min_pool_fee_rate.
    for disabled_rbf_rate in [0u64, 500, 1_000] {
        assert_eq!(
            compute_next_child_fee_decision(
                600,
                600,
                300,
                Some((480, 300)),
                Some(930),
                1_000,
                disabled_rbf_rate,
                20,
                100_000,
            ),
            ChildFeeDecision::RbfDisabled
        );
        assert_eq!(
            compute_next_child_fee(
                600,
                600,
                300,
                Some((480, 300)),
                Some(930),
                1_000,
                disabled_rbf_rate,
                20,
                100_000,
            ),
            None
        );
        assert_eq!(
            compute_next_child_fee_decision(
                600,
                600,
                300,
                None,
                None,
                1_000,
                disabled_rbf_rate,
                20,
                100_000,
            ),
            ChildFeeDecision::Fee(480)
        );
    }

    // Case 5: Pool fee rate resolution handles enabled, disabled, low devnet, and RPC error fallback.
    assert_eq!(resolve_pool_fee_rates(Some((1_000, 1_500))), (1_000, 1_500));
    assert_eq!(resolve_pool_fee_rates(Some((1_000, 1_000))), (1_000, 1_000));
    assert_eq!(resolve_pool_fee_rates(Some((1_000, 0))), (1_000, 1_000));
    assert_eq!(resolve_pool_fee_rates(Some((0, 500))), (1_000, 1_001));
    assert_eq!(resolve_pool_fee_rates(None), (1_000, 1_000));
}

#[test]
fn compute_next_child_fee_rejects_pinned_min_replace_fee() {
    use super::{compute_next_child_fee_decision, ChildFeeDecision};

    // Parent: 600B, fee 600. Prev child: 300B, fee 480. max_fee_rate = 100_000 (max pkg fee 90_000).
    // With min_rbf_rate = 1_500, step budget is 931 (local_rbf_floor 930 + 1 shannon rounding slack).
    // An attacker attaches a cell_dep descendant pushing min_replace_fee to 50_000 (< max cap!):
    // sweeper must reject it as Pinned rather than jumping straight toward max_fee_rate.
    let decision = compute_next_child_fee_decision(
        600,
        600,
        300,
        Some((480, 300)),
        Some(50_000),
        1000,
        1500,
        20,
        100_000,
    );
    assert!(
        matches!(
            decision,
            ChildFeeDecision::Pinned {
                adjusted_min_replace_fee: 50_000,
                step_budget: 931,
            }
        ),
        "expected Pinned decision, got {decision:?}"
    );
    assert_eq!(
        compute_next_child_fee(
            600,
            600,
            300,
            Some((480, 300)),
            Some(50_000),
            1000,
            1500,
            20,
            100_000
        ),
        None
    );
}

#[test]
fn compute_next_child_fee_enforces_local_rbf_floor_on_proposed_none_and_size_growth() {
    // Case 1: Status::Proposed returns min_replace_fee = None.
    // Parent: 600B, fee 600. Prev child: 300B, fee 480. New child: 300B.
    // target_child_fee = 696, but local RBF floor under min_rbf_rate = 1500 requires 480 + 450 = 930.
    let proposed_fee = compute_next_child_fee(
        600,
        600,
        300,
        Some((480, 300)),
        None,
        1000,
        1500,
        20,
        100_000,
    )
    .expect("Status::Proposed RBF must still satisfy local RBF floor");
    assert_eq!(proposed_fee, 930);
    assert!(u128::from(proposed_fee) * 300 > 480u128 * 300);

    // Case 2: Size growth S2 (344B) > S1 (300B) with high prev_fee (50_000) so strict feerate
    // increase dominates incremental relay fee:
    // strict_feerate_floor = floor(50_000 * 344 / 300) + 1 = 57_334.
    // RPC mrf for S1 = 50_450; adjusted_mrf = 50_450 + ceil(1500 * 44 / 1000) = 50_516.
    // New fee MUST be >= 57_334 so new_fee / 344 > 50_000 / 300.
    let high_rate_grown = compute_next_child_fee(
        600,
        600,
        344,
        Some((50_000, 300)),
        Some(50_450),
        1000,
        1500,
        1,
        200_000,
    )
    .expect("size-grown RBF must satisfy strict feerate increase");
    assert!(high_rate_grown >= 57_334);
    assert!(u128::from(high_rate_grown) * 300 > 50_000u128 * 344);

    // Case 3: Size growth S2 (344B) > S1 (300B) where incremental relay fee dominates and
    // min_rbf_rate = 1501 creates a 1-shannon ceil(a) + ceil(b) rounding difference:
    // RPC mrf for S1 = 480 + ceil(1501 * 300 / 1000) = 480 + 451 = 931.
    // adjusted_mrf = 931 + ceil(1501 * 44 / 1000) = 931 + 67 = 998.
    // local_rbf_floor = 480 + ceil(1501 * 344 / 1000) = 480 + 517 = 997.
    // step_budget = 997 + 1 = 998 -> must succeed and return 998 (>= 997).
    let grown_fee = compute_next_child_fee(
        600,
        600,
        344,
        Some((480, 300)),
        Some(931),
        1000,
        1501,
        20,
        100_000,
    )
    .expect("size-grown RBF with 1-shannon ceil rounding must succeed");
    assert_eq!(grown_fee, 998);
    assert!(grown_fee >= 480 + (1501u64 * 344).div_ceil(1000));

    // Case 4: local_rbf_floor exceeds max_fee_rate -> returns None (never underpay or exceed cap).
    // Parent: 600B, fee 600. Prev child: 300B, fee 480 (cur_pkg_rate = 1200).
    // max_fee_rate = 1400 -> max_total_fee for 900B = 1260 -> max_child_fee = 660 < local_rbf_floor (930).
    let over_cap_floor =
        compute_next_child_fee(600, 600, 300, Some((480, 300)), None, 1000, 1500, 20, 1400);
    assert_eq!(over_cap_floor, None);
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
        suppressed: false,
        registered_at_ms: 1_000,
        bump_count: 0,
        current_child: None,
        pending_child: None,
        unknown_since_ms: None,
    };
    let mut collector = MockCellCollector::new(vec![]);
    let built = build_cpfp_child_tx(
        &target,
        600,
        None,
        1000,
        1500,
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
        1500,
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
    let expected_mrf = built1.fee + (1500u64 * built1.size).div_ceil(1000);
    let built2 = build_cpfp_child_tx(
        &tight_target,
        600,
        Some(expected_mrf),
        1000,
        1500,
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
    assert!(built2.fee >= expected_mrf);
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
        suppressed: false,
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
        pending_child: None,
        unknown_since_ms: None,
    };

    store.insert_bump_target(target.clone());
    drop(store);
    let store = crate::store::open_store(dir.path()).expect("reopen store");
    assert_eq!(store.get_bump_target(&parent_hash), Some(target.clone()));
    assert_eq!(
        store.find_bump_targets_by_tracked_input(&tracked_op),
        vec![target.clone()]
    );
    assert_eq!(store.get_all_bump_targets(), vec![target]);

    // Ensure deletion persists across close/reopen.
    store.delete_bump_target(&parent_hash);
    drop(store);
    let store = crate::store::open_store(dir.path()).expect("reopen store after delete");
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
        suppressed: false,
        registered_at_ms: 10_000,
        bump_count: 0,
        current_child: None,
        pending_child: None,
        unknown_since_ms: None,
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
    // Missing cell data must fail closed (never silently accept data = None).
    assert!(
        verify_extra_fee_input_cell(&expected, &local_lock, "live", Some(&valid_output), None,)
            .is_err()
    );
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

    let owner = Hash256::from([0xA0; 32]);
    let reusable_outpoint = OutPoint::new([0xA1; 32].pack(), 0);
    let extra_outpoint = OutPoint::new([0xA2; 32].pack(), 0);
    let now_ms = crate::now_timestamp_as_millis_u64();

    // Pre-hold a reusable input belonging to an existing mempool child.
    held_cells::hold_for_sweeper(owner, [reusable_outpoint.clone()], now_ms);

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
        parent_tx_hash: owner,
        parent_size: 600,
        parent_fee: Some(600),
        bump_output_index: 0,
        bump_output_capacity: min_change,
        tracked_input: None,
        is_revocation: false,
        suppressed: false,
        registered_at_ms: 1_000,
        bump_count: 1,
        current_child: Some(ChildBumpState {
            tx_hash: Hash256::from([0xA3; 32]),
            fee: 1_000,
            size: 320,
            extra_fee_inputs: vec![reusable_extra.clone()],
            sent_at_ms: 2_000,
        }),
        pending_child: None,
        unknown_since_ms: None,
    };

    let mut collector = TakingCollector::with_pool(
        MockCellCollector::new(vec![extra_cell]),
        Taker::Sweeper(owner),
        PoolCheck::Spent(HashSet::new()),
    );

    // Require a fee larger than total available capacity (bump + reusable + extra - min_change)
    // via a high bump_percent so round 0 picks `extra_outpoint` and round 1 fails with
    // insufficient local wallet capacity.
    let err = match build_cpfp_child_tx(
        &target,
        600,
        None,
        1_000,
        1_500,
        2_000_000_000,
        100_000_000_000_000,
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
    held_cells::release_for_sweeper(owner, [reusable_outpoint]);
}

#[tokio::test]
async fn build_cpfp_child_tx_releases_newly_picked_cells_on_ok_none_and_max_rounds() {
    use super::MAX_EXTRA_FEE_COLLECT_ROUNDS;
    use crate::ckb::held_cells::{self, PoolCheck, Taker, TakingCollector};
    use ckb_sdk::traits::PrimaryScriptType;

    let _guard = held_cells::TEST_SERIAL.lock().await;
    let (signer, lock) = test_signer_and_lock();
    let min_change = CellOutput::new_builder()
        .lock(lock.clone())
        .build()
        .occupied_capacity(Capacity::shannons(0))
        .unwrap()
        .as_u64();
    let make_cell = |op: &OutPoint, cap: u64| LiveCell {
        output: CellOutput::new_builder()
            .lock(lock.clone())
            .capacity(cap)
            .build(),
        output_data: Bytes::default(),
        out_point: op.clone(),
        block_number: 1,
        tx_index: 0,
    };
    let now_ms = crate::now_timestamp_as_millis_u64();
    let holder = held_cells::new_holder();
    let mut query = CellQueryOptions::new(lock.clone(), PrimaryScriptType::Lock);
    query.min_total_capacity = 1;
    let base_target = BumpTarget {
        parent_tx_hash: Hash256::from([0xC0; 32]),
        parent_size: 1_000,
        parent_fee: Some(0),
        bump_output_index: 0,
        bump_output_capacity: min_change + 10_000_000,
        tracked_input: None,
        is_revocation: false,
        suppressed: false,
        registered_at_ms: 1_000,
        bump_count: 0,
        current_child: None,
        pending_child: None,
        unknown_since_ms: None,
    };

    // Probe 1-input child size dynamically to avoid brittle magic constants.
    let s0 = build_cpfp_child_tx(
        &base_target,
        0,
        None,
        1_000,
        1_500,
        20,
        10_000,
        &lock,
        vec![CellDep::default()],
        &signer,
        &mut MockCellCollector::new(vec![]),
        &[],
        None,
    )
    .await
    .unwrap()
    .unwrap()
    .size;

    // Case 1: Round 0 picks 1 extra cell, enlarging tx by 44B so round 1 hits MaxFeeRateReached -> Ok(None).
    let ok_none_op = OutPoint::new([0xC1; 32].pack(), 0);
    let mut ok_none_target = base_target.clone();
    ok_none_target.bump_output_capacity = min_change;
    let max_fee_rate = (10_000 * s0).div_ceil(1_000 + s0);
    let mut ok_none_collector = TakingCollector::with_pool(
        MockCellCollector::new(vec![make_cell(&ok_none_op, min_change)]),
        Taker::Sweeper(ok_none_target.parent_tx_hash),
        PoolCheck::Spent(HashSet::new()),
    );
    let res = build_cpfp_child_tx(
        &ok_none_target,
        0,
        None,
        10_000,
        15_000,
        20,
        max_fee_rate,
        &lock,
        vec![CellDep::default()],
        &signer,
        &mut ok_none_collector,
        &[],
        None,
    )
    .await
    .expect("MaxFeeRateReached returns Ok(None)");
    assert!(res.is_none());
    // Prove the extra cell was actually consumed from the collector in round 0, then released from held_cells.
    assert!(ok_none_collector
        .collect_live_cells_async(&query, false)
        .await
        .unwrap()
        .0
        .is_empty());
    let (taken, refused) = held_cells::take(
        vec![ok_none_op.clone()],
        &HashSet::new(),
        Taker::Funding(holder),
        now_ms,
    );
    assert_eq!(taken, vec![ok_none_op]);
    assert!(refused.is_empty());
    held_cells::hold_funding(holder, vec![]);

    // Case 2: Each 44B extra input adds 44_000 shannons of fee at 1_000_000 sh/KB while contributing
    // 43_000 shannons, so 1 cell is picked per round until MAX_EXTRA_FEE_COLLECT_ROUNDS is exceeded.
    let round_ops: Vec<OutPoint> = (0..=MAX_EXTRA_FEE_COLLECT_ROUNDS)
        .map(|i| OutPoint::new([0xD0 + i as u8; 32].pack(), 0))
        .collect();
    let round_cells = round_ops.iter().map(|op| make_cell(op, 43_000)).collect();
    let mut max_rounds_target = base_target;
    max_rounds_target.parent_tx_hash = Hash256::from([0xC2; 32]);
    max_rounds_target.bump_output_capacity = min_change + (1_000_000 * s0).div_ceil(1_000) - 1;
    let mut max_rounds_collector = TakingCollector::with_pool(
        MockCellCollector::new(round_cells),
        Taker::Sweeper(max_rounds_target.parent_tx_hash),
        PoolCheck::Spent(HashSet::new()),
    );
    let err = build_cpfp_child_tx(
        &max_rounds_target,
        0,
        None,
        1_000_000,
        1_500_000,
        20,
        10_000_000,
        &lock,
        vec![CellDep::default()],
        &signer,
        &mut max_rounds_collector,
        &[],
        None,
    )
    .await
    .err()
    .expect("exceeding max rounds should fail");
    assert!(
        err.to_string()
            .contains("exceeded max extra fee collection rounds"),
        "unexpected error: {err:#}"
    );
    // Prove all 9 cells were picked across the rounds, then released from held_cells.
    assert!(max_rounds_collector
        .collect_live_cells_async(&query, false)
        .await
        .unwrap()
        .0
        .is_empty());
    let (taken, refused) = held_cells::take(
        round_ops.clone(),
        &HashSet::new(),
        Taker::Funding(holder),
        now_ms,
    );
    assert_eq!(taken, round_ops);
    assert!(refused.is_empty());
    held_cells::hold_funding(holder, vec![]);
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

    let owner = Hash256::from([0xB0; 32]);
    let target = BumpTarget {
        parent_tx_hash: owner,
        parent_size: 600,
        parent_fee: Some(600),
        bump_output_index: 0,
        bump_output_capacity: min_change,
        tracked_input: None,
        is_revocation: false,
        suppressed: false,
        registered_at_ms: 1_000,
        bump_count: 0,
        current_child: None,
        pending_child: None,
        unknown_since_ms: None,
    };

    let mut collector = TakingCollector::with_pool(
        FailOnSecondCollect {
            inner: MockCellCollector::new(vec![extra_cell]),
        },
        Taker::Sweeper(owner),
        PoolCheck::Spent(HashSet::new()),
    );

    let err = match build_cpfp_child_tx(
        &target,
        600,
        None,
        1_000,
        1_500,
        2_000_000_000,
        100_000_000_000_000,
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

#[test]
fn reconcile_pending_child_promotes_discards_and_waits_without_corrupting_current_child() {
    use super::{reconcile_pending_child, PendingChildResolution};
    use ckb_jsonrpc_types::Status;

    let shared_extra = ExtraFeeInput {
        tx_hash: Hash256::from([0xC1; 32]),
        index: 0,
        capacity: 61_0000_0000,
    };
    let old_only_extra = ExtraFeeInput {
        tx_hash: Hash256::from([0xC2; 32]),
        index: 0,
        capacity: 61_0000_0000,
    };
    let pending_only_extra = ExtraFeeInput {
        tx_hash: Hash256::from([0xC3; 32]),
        index: 0,
        capacity: 61_0000_0000,
    };

    let current = ChildBumpState {
        tx_hash: Hash256::from([0xD1; 32]),
        fee: 1_000,
        size: 300,
        extra_fee_inputs: vec![shared_extra.clone(), old_only_extra.clone()],
        sent_at_ms: 1_000,
    };
    let pending = ChildBumpState {
        tx_hash: Hash256::from([0xD2; 32]),
        fee: 2_000,
        size: 344,
        extra_fee_inputs: vec![shared_extra.clone(), pending_only_extra.clone()],
        sent_at_ms: 2_000,
    };
    let base_target = BumpTarget {
        parent_tx_hash: Hash256::from([0xD0; 32]),
        parent_size: 600,
        parent_fee: Some(600),
        bump_output_index: 0,
        bump_output_capacity: 61_0000_0000,
        tracked_input: None,
        is_revocation: false,
        suppressed: false,
        registered_at_ms: 500,
        bump_count: 1,
        current_child: Some(current.clone()),
        pending_child: Some(pending.clone()),
        unknown_since_ms: None,
    };

    // Ambiguous RPC error keeps both slots intact and does not increment bump_count.
    let mut wait_target = base_target.clone();
    assert_eq!(
        reconcile_pending_child(&mut wait_target, Err(())),
        PendingChildResolution::Wait
    );
    assert_eq!(wait_target.current_child, Some(current.clone()));
    assert_eq!(wait_target.pending_child, Some(pending.clone()));
    assert_eq!(wait_target.bump_count, 1);

    // Rejected/Unknown/None discards pending_child, preserves current_child, and releases
    // ONLY inputs exclusive to pending_child (never shared_extra or old_only_extra).
    for status in [
        Ok(None),
        Ok(Some(Status::Rejected)),
        Ok(Some(Status::Unknown)),
    ] {
        let mut discard_target = base_target.clone();
        assert_eq!(
            reconcile_pending_child(&mut discard_target, status),
            PendingChildResolution::Discard {
                release_inputs: vec![pending_only_extra.out_point()],
            }
        );
        assert_eq!(discard_target.current_child, Some(current.clone()));
        assert_eq!(discard_target.pending_child, None);
        assert_eq!(discard_target.bump_count, 1);
    }

    // Pending/Proposed/Committed promotes pending_child -> current_child, increments bump_count,
    // and releases ONLY inputs exclusive to the old current_child.
    for status in [
        Ok(Some(Status::Pending)),
        Ok(Some(Status::Proposed)),
        Ok(Some(Status::Committed)),
    ] {
        let mut promote_target = base_target.clone();
        assert_eq!(
            reconcile_pending_child(&mut promote_target, status),
            PendingChildResolution::Promote {
                release_inputs: vec![old_only_extra.out_point()],
            }
        );
        assert_eq!(promote_target.current_child, Some(pending.clone()));
        assert_eq!(promote_target.pending_child, None);
        assert_eq!(promote_target.bump_count, 2);
    }
}

#[tokio::test]
async fn sweeper_holds_are_scoped_by_owner_and_suppress_remove_only_affects_settlement() {
    use parking_lot::Mutex;

    use super::{
        refresh_target_holds, remove_suppressed_non_revocation_targets,
        suppress_non_revocation_targets,
    };
    use crate::ckb::held_cells::{self, Taker};

    let _guard = held_cells::TEST_SERIAL.lock().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let store = crate::store::open_store(dir.path()).expect("open store");
    let store_lock = Mutex::new(());

    let commitment_op = OutPoint::new([0xE0; 32].pack(), 0);
    let settlement_owner = Hash256::from([0xE1; 32]);
    let revocation_owner = Hash256::from([0xE2; 32]);
    let settlement_extra = ExtraFeeInput {
        tx_hash: Hash256::from([0xE3; 32]),
        index: 0,
        capacity: 61_0000_0000,
    };
    let revocation_extra = ExtraFeeInput {
        tx_hash: Hash256::from([0xE4; 32]),
        index: 0,
        capacity: 61_0000_0000,
    };
    let revocation_pending_extra = ExtraFeeInput {
        tx_hash: Hash256::from([0xE5; 32]),
        index: 0,
        capacity: 61_0000_0000,
    };

    let mut settlement_target = BumpTarget {
        parent_tx_hash: settlement_owner,
        parent_size: 500,
        parent_fee: Some(500),
        bump_output_index: 0,
        bump_output_capacity: 61_0000_0000,
        tracked_input: Some((Hash256::from([0xE0; 32]), 0)),
        is_revocation: false,
        suppressed: false,
        registered_at_ms: 1_000,
        bump_count: 1,
        current_child: Some(ChildBumpState {
            tx_hash: Hash256::from([0xE6; 32]),
            fee: 1_000,
            size: 300,
            extra_fee_inputs: vec![settlement_extra.clone()],
            sent_at_ms: 2_000,
        }),
        pending_child: None,
        unknown_since_ms: None,
    };
    let mut revocation_target = BumpTarget {
        parent_tx_hash: revocation_owner,
        parent_size: 500,
        parent_fee: Some(500),
        bump_output_index: 0,
        bump_output_capacity: 61_0000_0000,
        tracked_input: Some((Hash256::from([0xE0; 32]), 0)),
        is_revocation: true,
        suppressed: false,
        registered_at_ms: 1_500,
        bump_count: 1,
        current_child: Some(ChildBumpState {
            tx_hash: Hash256::from([0xE7; 32]),
            fee: 1_500,
            size: 300,
            extra_fee_inputs: vec![revocation_extra.clone()],
            sent_at_ms: 2_500,
        }),
        pending_child: Some(ChildBumpState {
            tx_hash: Hash256::from([0xE8; 32]),
            fee: 2_000,
            size: 344,
            extra_fee_inputs: vec![revocation_pending_extra.clone()],
            sent_at_ms: 3_000,
        }),
        unknown_since_ms: None,
    };

    store.insert_bump_target(settlement_target.clone());
    store.insert_bump_target(revocation_target.clone());

    let t0 = 10_000u64;
    refresh_target_holds(&settlement_target, t0);
    refresh_target_holds(&revocation_target, t0);

    // Refresh revocation holds at t0 + 20m so they stay held past t0 + 30m.
    let t1 = t0 + 20 * 60 * 1000;
    refresh_target_holds(&revocation_target, t1);

    // Removing suppressed targets before suppression is a no-op.
    assert_eq!(
        remove_suppressed_non_revocation_targets(&store, &store_lock, &commitment_op),
        0
    );
    assert!(store.get_bump_target(&settlement_owner).is_some());

    // Suppressing marks ONLY the non-revocation settlement target as suppressed without
    // deleting it or releasing its holds yet (so watchtower can still read it for RBF).
    assert_eq!(
        suppress_non_revocation_targets(&store, &store_lock, &commitment_op),
        1
    );
    assert!(
        store
            .get_bump_target(&settlement_owner)
            .expect("suppressed settlement stays persisted")
            .suppressed
    );
    assert!(
        !store
            .get_bump_target(&revocation_owner)
            .expect("revocation untouched")
            .suppressed
    );

    // Removing suppressed targets deletes ONLY the suppressed non-revocation settlement and its holds.
    assert_eq!(
        remove_suppressed_non_revocation_targets(&store, &store_lock, &commitment_op),
        1
    );
    assert!(store.get_bump_target(&settlement_owner).is_none());
    assert!(store.get_bump_target(&revocation_owner).is_some());

    // A stale in-tick snapshot of the removed settlement must NOT re-hold its cells.
    assert!(!super::refresh_target_holds_if_tracked(
        &store,
        &store_lock,
        &mut settlement_target,
        t1
    ));
    assert!(super::refresh_target_holds_if_tracked(
        &store,
        &store_lock,
        &mut revocation_target,
        t1
    ));

    // Settlement's cell is now free for Funding; both revocation cells remain held even past t0 + 30m.
    let t2 = t0 + held_cells::SWEEPER_HOLD_MS + 1;
    let holder = held_cells::new_holder();
    let (taken, refused) = held_cells::take(
        vec![
            settlement_extra.out_point(),
            revocation_extra.out_point(),
            revocation_pending_extra.out_point(),
        ],
        &HashSet::new(),
        Taker::Funding(holder),
        t2,
    );
    assert_eq!(taken, vec![settlement_extra.out_point()]);
    assert_eq!(
        refused,
        vec![
            revocation_extra.out_point(),
            revocation_pending_extra.out_point(),
        ]
    );

    // Releasing owner A for a cell also held by owner B must NOT clear owner B's hold.
    held_cells::hold_for_sweeper(settlement_owner, [revocation_extra.out_point()], t2);
    held_cells::release_for_sweeper(settlement_owner, [revocation_extra.out_point()]);
    let (taken2, refused2) = held_cells::take(
        vec![revocation_extra.out_point()],
        &HashSet::new(),
        Taker::Funding(holder),
        t2,
    );
    assert!(taken2.is_empty());
    assert_eq!(refused2, vec![revocation_extra.out_point()]);

    held_cells::hold_funding(holder, vec![]);
    held_cells::release_all_for_sweeper(revocation_owner);
}

#[tokio::test]
async fn suppression_prevents_new_pending_child_preserves_flag_and_never_resurrects() {
    use parking_lot::Mutex;

    use super::{
        is_target_eligible_for_bump, persist_if_still_tracked, refresh_target_holds,
        remove_suppressed_non_revocation_targets, stage_pending_child_if_eligible,
        suppress_non_revocation_targets,
    };
    use crate::ckb::held_cells::{self, Taker};

    let _guard = held_cells::TEST_SERIAL.lock().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let store = crate::store::open_store(dir.path()).expect("open store");
    let store_lock = Mutex::new(());

    let commitment_op = OutPoint::new([0xF5; 32].pack(), 0);
    let owner = Hash256::from([0xF6; 32]);
    let existing_extra = ExtraFeeInput {
        tx_hash: Hash256::from([0xF7; 32]),
        index: 0,
        capacity: 61_0000_0000,
    };
    let newly_picked_extra = ExtraFeeInput {
        tx_hash: Hash256::from([0xF8; 32]),
        index: 1,
        capacity: 61_0000_0000,
    };

    let initial_target = BumpTarget {
        parent_tx_hash: owner,
        parent_size: 500,
        parent_fee: Some(500),
        bump_output_index: 0,
        bump_output_capacity: 61_0000_0000,
        tracked_input: Some((Hash256::from([0xF5; 32]), 0)),
        is_revocation: false,
        suppressed: false,
        registered_at_ms: 1_000,
        bump_count: 1,
        current_child: Some(ChildBumpState {
            tx_hash: Hash256::from([0xF9; 32]),
            fee: 1_000,
            size: 300,
            extra_fee_inputs: vec![existing_extra.clone()],
            sent_at_ms: 2_000,
        }),
        pending_child: None,
        unknown_since_ms: None,
    };
    store.insert_bump_target(initial_target.clone());

    let now_ms = 50_000u64;
    refresh_target_holds(&initial_target, now_ms);

    // Concurrent `SuppressTrackedInput` flips `suppressed = true` while a tick holds a stale
    // snapshot with `suppressed = false`.
    let mut stale_tick_target = initial_target.clone();
    assert_eq!(
        suppress_non_revocation_targets(&store, &store_lock, &commitment_op),
        1
    );

    // Metadata updates (e.g. `unknown_since_ms`) from the stale tick must preserve `suppressed: true`.
    stale_tick_target.unknown_since_ms = Some(now_ms);
    assert!(persist_if_still_tracked(
        &store,
        &store_lock,
        &mut stale_tick_target
    ));
    assert!(stale_tick_target.suppressed);
    let stored = store.get_bump_target(&owner).expect("still stored");
    assert!(stored.suppressed);
    assert_eq!(stored.unknown_since_ms, Some(now_ms));

    // Bump eligibility must reject a suppressed target even from a stale snapshot.
    let mut stale_for_bump = initial_target.clone();
    assert!(!is_target_eligible_for_bump(
        &store,
        &store_lock,
        &mut stale_for_bump
    ));
    assert!(stale_for_bump.suppressed);

    // Staging a newly built `pending_child` from a stale tick must abort, keep `pending_child`
    // `None`, release `newly_picked_extra`, and preserve `existing_extra`'s hold.
    held_cells::hold_for_sweeper(owner, [newly_picked_extra.out_point()], now_ms);
    let candidate_pending = ChildBumpState {
        tx_hash: Hash256::from([0xFA; 32]),
        fee: 2_000,
        size: 344,
        extra_fee_inputs: vec![existing_extra.clone(), newly_picked_extra.clone()],
        sent_at_ms: now_ms,
    };
    let mut stale_for_stage = initial_target.clone();
    assert!(!stage_pending_child_if_eligible(
        &store,
        &store_lock,
        &mut stale_for_stage,
        candidate_pending.clone(),
        vec![newly_picked_extra.out_point()],
        now_ms,
    ));
    let stored_after_stage = store.get_bump_target(&owner).expect("still stored");
    assert!(stored_after_stage.suppressed);
    assert!(stored_after_stage.pending_child.is_none());

    // `newly_picked_extra` must be released immediately while `existing_extra` remains held.
    let holder = held_cells::new_holder();
    let (taken, refused) = held_cells::take(
        vec![newly_picked_extra.out_point(), existing_extra.out_point()],
        &HashSet::new(),
        Taker::Funding(holder),
        now_ms,
    );
    assert_eq!(taken, vec![newly_picked_extra.out_point()]);
    assert_eq!(refused, vec![existing_extra.out_point()]);
    held_cells::hold_funding(holder, vec![]);

    // Now remove the suppressed target; subsequent stale persists/stages must NOT resurrect it.
    assert_eq!(
        remove_suppressed_non_revocation_targets(&store, &store_lock, &commitment_op),
        1
    );
    assert!(store.get_bump_target(&owner).is_none());

    let mut stale_after_remove = initial_target.clone();
    assert!(!persist_if_still_tracked(
        &store,
        &store_lock,
        &mut stale_after_remove
    ));
    assert!(store.get_bump_target(&owner).is_none());

    held_cells::hold_for_sweeper(owner, [newly_picked_extra.out_point()], now_ms);
    assert!(!stage_pending_child_if_eligible(
        &store,
        &store_lock,
        &mut stale_after_remove,
        candidate_pending,
        vec![newly_picked_extra.out_point()],
        now_ms,
    ));
    assert!(store.get_bump_target(&owner).is_none());
    let (taken2, refused2) = held_cells::take(
        vec![newly_picked_extra.out_point(), existing_extra.out_point()],
        &HashSet::new(),
        Taker::Funding(holder),
        now_ms,
    );
    assert_eq!(
        taken2,
        vec![newly_picked_extra.out_point(), existing_extra.out_point()]
    );
    assert!(refused2.is_empty());
    held_cells::hold_funding(holder, vec![]);
}

#[tokio::test]
async fn cleanup_target_deletes_from_store_before_releasing_holds() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    use parking_lot::Mutex;

    use super::{cleanup_target, refresh_target_holds};
    use crate::ckb::held_cells::{self, Taker};

    struct AssertHeldOnDeleteStore {
        checked_outpoint: OutPoint,
        now_ms: u64,
        deleted_while_held: Arc<AtomicBool>,
    }

    impl SweeperStore for AssertHeldOnDeleteStore {
        fn get_bump_target(&self, _parent_tx_hash: &Hash256) -> Option<BumpTarget> {
            None
        }

        fn insert_bump_target(&self, _target: BumpTarget) {}

        fn delete_bump_target(&self, _parent_tx_hash: &Hash256) {
            // At the exact moment the DB record is deleted, the sweeper hold MUST still be active
            // (delete-before-release ordering).
            let holder = held_cells::new_holder();
            let (taken, refused) = held_cells::take(
                vec![self.checked_outpoint.clone()],
                &HashSet::new(),
                Taker::Funding(holder),
                self.now_ms,
            );
            held_cells::hold_funding(holder, vec![]);
            assert!(
                taken.is_empty() && refused == vec![self.checked_outpoint.clone()],
                "sweeper hold was released BEFORE store.delete_bump_target!"
            );
            self.deleted_while_held.store(true, Ordering::SeqCst);
        }

        fn get_all_bump_targets(&self) -> Vec<BumpTarget> {
            Vec::new()
        }
    }

    let _guard = held_cells::TEST_SERIAL.lock().await;
    let owner = Hash256::from([0xFB; 32]);
    let extra = ExtraFeeInput {
        tx_hash: Hash256::from([0xFC; 32]),
        index: 0,
        capacity: 61_0000_0000,
    };
    let target = BumpTarget {
        parent_tx_hash: owner,
        parent_size: 500,
        parent_fee: Some(500),
        bump_output_index: 0,
        bump_output_capacity: 61_0000_0000,
        tracked_input: None,
        is_revocation: false,
        suppressed: true,
        registered_at_ms: 1_000,
        bump_count: 1,
        current_child: Some(ChildBumpState {
            tx_hash: Hash256::from([0xFD; 32]),
            fee: 1_000,
            size: 300,
            extra_fee_inputs: vec![extra.clone()],
            sent_at_ms: 2_000,
        }),
        pending_child: None,
        unknown_since_ms: None,
    };

    let now_ms = 20_000u64;
    refresh_target_holds(&target, now_ms);

    let deleted_while_held = Arc::new(AtomicBool::new(false));
    let store = AssertHeldOnDeleteStore {
        checked_outpoint: extra.out_point(),
        now_ms,
        deleted_while_held: deleted_while_held.clone(),
    };
    let store_lock = Mutex::new(());

    cleanup_target(&store, &store_lock, &target);
    assert!(deleted_while_held.load(Ordering::SeqCst));

    // After cleanup_target completes, the hold must be released.
    let holder = held_cells::new_holder();
    let (taken, refused) = held_cells::take(
        vec![extra.out_point()],
        &HashSet::new(),
        Taker::Funding(holder),
        now_ms,
    );
    assert_eq!(taken, vec![extra.out_point()]);
    assert!(refused.is_empty());
    held_cells::hold_funding(holder, vec![]);
}

#[tokio::test]
async fn sweep_tick_cancellation_aborts_await_and_resets_tick_running_guard() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    use tokio_util::sync::CancellationToken;

    use super::{await_or_cancel, SweepAwait, SweepTickGuard};

    let running = Arc::new(AtomicBool::new(true));
    let cancel = CancellationToken::new();
    let cancel_trigger = cancel.clone();
    let running_in_task = running.clone();

    let handle = tokio::spawn(async move {
        let _guard = SweepTickGuard(running_in_task);
        let res = await_or_cancel(&cancel, std::future::pending::<()>()).await;
        assert_eq!(res, SweepAwait::Cancelled);
    });

    cancel_trigger.cancel();
    handle.await.expect("cancelled task exits cleanly");
    assert!(
        !running.load(Ordering::SeqCst),
        "SweepTickGuard must reset tick_running on cancellation"
    );
}

#[test]
fn sweep_tick_guard_resets_flag_on_panic() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    use super::SweepTickGuard;

    let running = Arc::new(AtomicBool::new(true));
    let running_clone = running.clone();
    let panicked = std::panic::catch_unwind(move || {
        let _guard = SweepTickGuard(running_clone);
        panic!("simulated sweep tick panic");
    });
    assert!(panicked.is_err());
    assert!(!running.load(Ordering::SeqCst));
}

#[test]
fn confirmation_depth_and_late_unknown_grace_protect_against_shallow_reorgs() {
    use super::{
        handle_unknown_parent_status, has_sufficient_confirmations, UnknownParentAction,
        SWEEPER_CONFIRMATIONS,
    };

    assert_eq!(SWEEPER_CONFIRMATIONS, 4);
    assert!(!has_sufficient_confirmations(Some(100), Some(100), 4)); // 1 conf
    assert!(!has_sufficient_confirmations(Some(100), Some(101), 4)); // 2 confs
    assert!(!has_sufficient_confirmations(Some(100), Some(102), 4)); // 3 confs
    assert!(has_sufficient_confirmations(Some(100), Some(103), 4)); // 4 confs
    assert!(has_sufficient_confirmations(Some(100), Some(110), 4)); // 11 confs
    assert!(!has_sufficient_confirmations(Some(105), Some(100), 4)); // stale tip
    assert!(!has_sufficient_confirmations(None, Some(110), 4));
    assert!(!has_sufficient_confirmations(Some(100), None, 4));

    // Target registered at t = 1_000, experiences a late shallow reorg at t = 500_000
    // (well past unknown_grace_ms = 60_000). Must get full grace from first Unknown!
    let mut target = BumpTarget {
        parent_tx_hash: Hash256::from([0xF1; 32]),
        parent_size: 500,
        parent_fee: Some(500),
        bump_output_index: 0,
        bump_output_capacity: 61_0000_0000,
        tracked_input: None,
        is_revocation: false,
        suppressed: false,
        registered_at_ms: 1_000,
        bump_count: 1,
        current_child: None,
        pending_child: None,
        unknown_since_ms: None,
    };
    let grace = 60_000;
    assert_eq!(
        handle_unknown_parent_status(&mut target, 500_000, grace),
        UnknownParentAction::RecordFirstUnknown
    );
    assert_eq!(target.unknown_since_ms, Some(500_000));
    assert_eq!(
        handle_unknown_parent_status(&mut target, 559_999, grace),
        UnknownParentAction::WaitWithinGrace
    );
    assert_eq!(
        handle_unknown_parent_status(&mut target, 560_000, grace),
        UnknownParentAction::Cleanup
    );
}

#[test]
fn sort_bump_targets_prioritizes_revocations_first() {
    use super::sort_bump_targets;

    let make = |byte: u8, is_revocation: bool, registered_at_ms: u64| BumpTarget {
        parent_tx_hash: Hash256::from([byte; 32]),
        parent_size: 500,
        parent_fee: Some(500),
        bump_output_index: 0,
        bump_output_capacity: 61_0000_0000,
        tracked_input: None,
        is_revocation,
        suppressed: false,
        registered_at_ms,
        bump_count: 0,
        current_child: None,
        pending_child: None,
        unknown_since_ms: None,
    };

    let mut targets = vec![
        make(0x01, false, 100),
        make(0x02, true, 500),
        make(0x03, false, 50),
        make(0x04, true, 200),
    ];
    sort_bump_targets(&mut targets);
    let order: Vec<(Hash256, bool)> = targets
        .into_iter()
        .map(|t| (t.parent_tx_hash, t.is_revocation))
        .collect();
    assert_eq!(
        order,
        vec![
            (Hash256::from([0x04; 32]), true),
            (Hash256::from([0x02; 32]), true),
            (Hash256::from([0x03; 32]), false),
            (Hash256::from([0x01; 32]), false),
        ]
    );
}
