use std::collections::{HashMap, HashSet};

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
    build_cpfp_child_tx, compute_next_child_fee, find_bumpable_output,
    restore_persisted_bump_targets, BumpTarget, ChildBumpState, ExtraFeeInput,
    ExtraInputTxResolver, SweeperStore,
};
use crate::ckb::signer::LocalSigner;

#[derive(Clone, Default)]
struct MockTxResolver {
    txs: HashMap<Hash256, TransactionView>,
}

impl MockTxResolver {
    fn insert(&mut self, tx: TransactionView) -> Hash256 {
        let hash: Hash256 = tx.hash().into();
        self.txs.insert(hash, tx);
        hash
    }

    fn insert_at_key(&mut self, key: Hash256, tx: TransactionView) {
        self.txs.insert(key, tx);
    }
}

#[async_trait::async_trait]
impl ExtraInputTxResolver for MockTxResolver {
    async fn get_transaction(
        &self,
        tx_hash: &Hash256,
    ) -> Result<Option<TransactionView>, anyhow::Error> {
        Ok(self.txs.get(tx_hash).cloned())
    }
}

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
        registered_at_ms: 1_000,
        bump_count: 0,
        current_child: None,
    };
    let mut collector = MockCellCollector::new(vec![]);
    let tx_resolver = MockTxResolver::default();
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
        &tx_resolver,
        &[],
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
    let extra_output = CellOutput::new_builder()
        .lock(lock.clone())
        .capacity(min_change + 50_000)
        .build();
    let extra_prev_tx = Transaction::default()
        .as_advanced_builder()
        .output(extra_output.clone())
        .output_data(Bytes::default().pack())
        .build();
    let mut tx_resolver2 = MockTxResolver::default();
    let extra_tx_hash = tx_resolver2.insert(extra_prev_tx);
    let extra_outpoint = OutPoint::new(extra_tx_hash.into(), 0);
    let extra_cell = LiveCell {
        output: extra_output,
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
        &tx_resolver2,
        &[],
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
        &tx_resolver2,
        &built1.extra_fee_inputs,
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
        store.find_bump_target_by_tracked_input(&tracked_op),
        Some(target.clone())
    );
    assert_eq!(store.get_all_bump_targets(), vec![target]);

    // Ensure deletion cleans up completely.
    store.delete_bump_target(&parent_hash);
    assert_eq!(store.get_bump_target(&parent_hash), None);
    assert_eq!(store.find_bump_target_by_tracked_input(&tracked_op), None);
    assert!(store.get_all_bump_targets().is_empty());
}

#[tokio::test]
async fn fund_commitment_tx_preserves_funding_sighash_v1_message_and_witness0() {
    use fiber_types::channel_signer::{
        build_funding_lock_witness, compute_funding_sighash_v1_message, FUNDING_SIGHASH_MODE_PREFIX,
    };
    use fiber_types::ChannelFeatures;

    assert!(ChannelFeatures::V2_FLEXIBLE_COMMITMENT_FEE.supports_flexible_commitment_fee());
    assert!(!ChannelFeatures::V2.supports_flexible_commitment_fee());
    assert_eq!(
        ChannelFeatures::V2_FLEXIBLE_COMMITMENT_FEE.onchain_commitment_lock_args_byte(),
        1
    );

    let (signer, wallet_lock) = test_signer_and_lock();
    let commitment_lock = test_lock(0xEE);
    let witness0 = build_funding_lock_witness([0x11; 32], [0x22; 64], true, 1);
    assert_eq!(witness0.len(), 114);
    assert_eq!(
        build_funding_lock_witness([0x11; 32], [0x22; 64], false, 1).len(),
        112
    );

    let base_tx = Transaction::default()
        .as_advanced_builder()
        .input(
            ckb_types::packed::CellInput::new_builder()
                .previous_output(OutPoint::new([0x99; 32].pack(), 0))
                .build(),
        )
        .output(
            CellOutput::new_builder()
                .lock(commitment_lock)
                .capacity(200_0000_0000u64)
                .build(),
        )
        .output_data(Bytes::from(vec![0x01; 16]).pack())
        .witness(Bytes::from(witness0.clone()).pack())
        .build();

    let msg_before =
        compute_funding_sighash_v1_message(&base_tx.data(), FUNDING_SIGHASH_MODE_PREFIX, 1)
            .expect("compute sighash v1 before funding");

    let fee_output = CellOutput::new_builder()
        .lock(wallet_lock.clone())
        .capacity(100_0000_0000u64)
        .build();
    let fee_prev_tx = Transaction::default()
        .as_advanced_builder()
        .output(fee_output.clone())
        .output_data(Bytes::default().pack())
        .build();
    let mut tx_resolver = MockTxResolver::default();
    let fee_tx_hash = tx_resolver.insert(fee_prev_tx);
    let fee_cell = LiveCell {
        output: fee_output,
        output_data: Bytes::default(),
        out_point: OutPoint::new(fee_tx_hash.into(), 0),
        block_number: 5,
        tx_index: 0,
    };
    let mut collector = MockCellCollector::new(vec![fee_cell]);

    let (funded_tx, fee_inputs) = super::fund_commitment_tx_with_fee_inputs(
        base_tx.clone(),
        2_000,
        &wallet_lock,
        vec![CellDep::default()],
        &signer,
        &mut collector,
        &tx_resolver,
    )
    .await
    .expect("fund commitment tx");

    assert_eq!(fee_inputs.len(), 1);
    assert_eq!(funded_tx.inputs().len(), 2);
    assert_eq!(funded_tx.outputs().len(), 2);
    assert_eq!(funded_tx.witnesses().len(), 2);
    assert_eq!(
        funded_tx.witnesses().get(0).unwrap().raw_data().as_ref(),
        witness0.as_slice()
    );
    assert_ne!(funded_tx.hash(), base_tx.hash());

    // Appending fee input + change output MUST keep funding-lock sighash v1 message identical!
    let msg_after =
        compute_funding_sighash_v1_message(&funded_tx.data(), FUNDING_SIGHASH_MODE_PREFIX, 1)
            .expect("compute sighash v1 after funding");
    assert_eq!(msg_before, msg_after);

    // Output[1] is a local pure-CKB change cell, so Sweeper's find_bumpable_output picks it up!
    let bumpable = find_bumpable_output(&funded_tx, &wallet_lock);
    assert!(matches!(bumpable, Some((1, cap)) if cap < 100_0000_0000));
}

#[tokio::test]
async fn build_cpfp_child_tx_rejects_mismatched_extra_input_on_first_child_and_replacement() {
    let (signer, lock) = test_signer_and_lock();
    let min_change = CellOutput::new_builder()
        .lock(lock.clone())
        .build()
        .occupied_capacity(Capacity::shannons(0))
        .unwrap()
        .as_u64();

    let target = BumpTarget {
        parent_tx_hash: Hash256::from([0x22; 32]),
        parent_size: 600,
        parent_fee: Some(600),
        bump_output_index: 1,
        bump_output_capacity: min_change,
        tracked_input: None,
        registered_at_ms: 1_000,
        bump_count: 0,
        current_child: None,
    };

    // Actual previous transaction has 1000 CKB output, but indexer claims 100 CKB.
    let actual_output = CellOutput::new_builder()
        .lock(lock.clone())
        .capacity(1000_0000_0000u64)
        .build();
    let prev_tx = Transaction::default()
        .as_advanced_builder()
        .output(actual_output)
        .output_data(Bytes::default().pack())
        .build();
    let mut resolver = MockTxResolver::default();
    let prev_tx_hash = resolver.insert(prev_tx.clone());

    // 1. First child: capacity mismatch between collector and actual tx output -> rejected!
    let spoofed_cell = LiveCell {
        output: CellOutput::new_builder()
            .lock(lock.clone())
            .capacity(100_0000_0000u64)
            .build(),
        output_data: Bytes::default(),
        out_point: OutPoint::new(prev_tx_hash.into(), 0),
        block_number: 1,
        tx_index: 0,
    };
    let mut collector = MockCellCollector::new(vec![spoofed_cell]);
    let err = build_cpfp_child_tx(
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
        &resolver,
        &[],
    )
    .await
    .err()
    .expect("mismatched extra-input capacity must be rejected before signing");
    assert!(
        err.to_string().contains("capacity mismatch"),
        "unexpected error: {err}"
    );

    // 2. First child: resolver returns a tx whose computed hash does not match outpoint tx_hash.
    let wrong_hash = Hash256::from([0xAA; 32]);
    let mut bad_hash_resolver = MockTxResolver::default();
    bad_hash_resolver.insert_at_key(wrong_hash, prev_tx);
    let bad_hash_cell = LiveCell {
        output: CellOutput::new_builder()
            .lock(lock.clone())
            .capacity(1000_0000_0000u64)
            .build(),
        output_data: Bytes::default(),
        out_point: OutPoint::new(wrong_hash.into(), 0),
        block_number: 1,
        tx_index: 0,
    };
    let mut collector_bad_hash = MockCellCollector::new(vec![bad_hash_cell]);
    let err = build_cpfp_child_tx(
        &target,
        600,
        None,
        1000,
        20,
        100_000,
        &lock,
        vec![CellDep::default()],
        &signer,
        &mut collector_bad_hash,
        &bad_hash_resolver,
        &[],
    )
    .await
    .err()
    .expect("tx hash mismatch must be rejected");
    assert!(
        err.to_string().contains("hash mismatch"),
        "unexpected error: {err}"
    );

    // 3. First child: actual tx output has a type script or non-empty data -> rejected!
    let udt_prev_tx = Transaction::default()
        .as_advanced_builder()
        .output(
            CellOutput::new_builder()
                .lock(lock.clone())
                .type_(Some(test_lock(0xCC)).pack())
                .capacity(200_0000_0000u64)
                .build(),
        )
        .output_data(Bytes::default().pack())
        .build();
    let udt_tx_hash = resolver.insert(udt_prev_tx);
    let udt_spoofed_cell = LiveCell {
        output: CellOutput::new_builder()
            .lock(lock.clone())
            .capacity(200_0000_0000u64)
            .build(),
        output_data: Bytes::default(),
        out_point: OutPoint::new(udt_tx_hash.into(), 0),
        block_number: 1,
        tx_index: 0,
    };
    let mut collector_udt = MockCellCollector::new(vec![udt_spoofed_cell]);
    let err = build_cpfp_child_tx(
        &target,
        600,
        None,
        1000,
        20,
        100_000,
        &lock,
        vec![CellDep::default()],
        &signer,
        &mut collector_udt,
        &resolver,
        &[],
    )
    .await
    .err()
    .expect("extra input with type script in actual tx must be rejected");
    assert!(
        err.to_string().contains("type script"),
        "unexpected error: {err}"
    );

    // 4. Replacement: persisted reusable extra input has tampered capacity -> rejected!
    let mut empty_collector = MockCellCollector::new(vec![]);
    let tampered_reusable = vec![ExtraFeeInput {
        tx_hash: prev_tx_hash,
        index: 0,
        capacity: 100_0000_0000u64, // actual is 1000 CKB
    }];
    let err = build_cpfp_child_tx(
        &target,
        600,
        Some(1_500),
        1000,
        20,
        100_000,
        &lock,
        vec![CellDep::default()],
        &signer,
        &mut empty_collector,
        &resolver,
        &tampered_reusable,
    )
    .await
    .err()
    .expect("replacement with mismatched persisted extra-input capacity must be rejected");
    assert!(
        err.to_string().contains("capacity mismatch"),
        "unexpected error: {err}"
    );
}

#[test]
fn sweeper_startup_restores_valid_targets_and_preserves_corrupted_record() {
    use fiber_store::{BatchWriter, StorageBackend};
    use fiber_types::schema::SWEEPER_BUMP_TARGET_PREFIX;

    let dir = tempfile::tempdir().expect("tempdir");
    let store = crate::store::open_store(dir.path()).expect("open store");

    let target1 = BumpTarget {
        parent_tx_hash: Hash256::from([0x11; 32]),
        parent_size: 600,
        parent_fee: Some(1_000),
        bump_output_index: 0,
        bump_output_capacity: 100_0000_0000,
        tracked_input: None,
        registered_at_ms: 10_000,
        bump_count: 0,
        current_child: None,
    };
    let target2 = BumpTarget {
        parent_tx_hash: Hash256::from([0x33; 32]),
        parent_size: 700,
        parent_fee: Some(1_200),
        bump_output_index: 1,
        bump_output_capacity: 200_0000_0000,
        tracked_input: None,
        registered_at_ms: 20_000,
        bump_count: 1,
        current_child: Some(ChildBumpState {
            tx_hash: Hash256::from([0x44; 32]),
            fee: 2_000,
            size: 320,
            extra_fee_inputs: vec![ExtraFeeInput {
                tx_hash: Hash256::from([0x55; 32]),
                index: 0,
                capacity: 61_0000_0000,
            }],
            sent_at_ms: 21_000,
        }),
    };
    store.insert_bump_target(target1.clone());
    store.insert_bump_target(target2.clone());

    // Inject an unreadable record between the two valid keys.
    let corrupted_hash = Hash256::from([0x22; 32]);
    let corrupted_key = [&[SWEEPER_BUMP_TARGET_PREFIX], corrupted_hash.as_ref()].concat();
    let corrupted_bytes = vec![0xDE, 0xAD, 0xBE, 0xEF];
    let mut batch = store.batch();
    batch.put(corrupted_key.clone(), corrupted_bytes.clone());
    batch.commit();

    // Restoration must NOT panic: both valid records are restored, corrupted record is diagnosed.
    let restored = restore_persisted_bump_targets(&store, 30_000);
    assert_eq!(restored.valid.len(), 2);
    assert!(restored.valid.contains(&target1));
    assert!(restored.valid.contains(&target2));
    assert_eq!(restored.corrupted.len(), 1);
    assert_eq!(restored.corrupted[0].parent_tx_hash, Some(corrupted_hash));
    assert_eq!(restored.corrupted[0].key, corrupted_key);
    assert!(!restored.corrupted[0].error.is_empty());

    // Original raw bytes for the corrupted record must be preserved intact for repair.
    assert_eq!(store.get(&corrupted_key), Some(corrupted_bytes));
    assert!(store.has_bump_target_key(&corrupted_hash));
    assert_eq!(store.get_bump_target(&corrupted_hash), None);
}
