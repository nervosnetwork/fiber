use std::collections::BTreeSet;

use ckb_hash::blake2b_256;
use ckb_types::core::TransactionBuilder;
use ckb_types::packed::{Byte32, Bytes, CellInput, CellOutput, OutPoint, Script};
use ckb_types::prelude::*;
use fnn::fiber::Hash256;
use fnn::fiber_types::channel_v2_validation::XUDT_COMPATIBLE_WITNESS;
use fnn::fiber_types::ChannelFeatures;
use fnn::simulation::SimSettlementTransition;

use super::{verify_settlement_step, WatchtowerSettlementFuzzer};
use crate::fuzz::FuzzRunner;
use crate::oracle::CoverageTracker;

#[test]
fn watchtower_settlement_positive_run_succeeds() {
    let fuzzer = WatchtowerSettlementFuzzer;
    let report = FuzzRunner::run_one(&fuzzer, 42, 128).expect("positive run must pass");
    assert_eq!(report.fuzzer, "watchtower_settlement");
    assert_eq!(report.steps, 128);
    assert!(report.invariants_checked >= 128);
    assert!(
        report.metrics.get("ckb_cases").copied().unwrap_or(0) > 0
            && report.metrics.get("udt_cases").copied().unwrap_or(0) > 0,
        "must exercise both CKB and UDT commitments: {:?}",
        report.metrics
    );
    assert!(
        report.metrics.get("successor_steps").copied().unwrap_or(0) > 0
            && report.metrics.get("terminal_steps").copied().unwrap_or(0) > 0,
        "must exercise both Successor and Terminal transitions: {:?}",
        report.metrics
    );
}

#[test]
fn watchtower_settlement_verify_determinism_3x() {
    let fuzzer = WatchtowerSettlementFuzzer;
    let report = FuzzRunner::verify_determinism_3x(&fuzzer, 1337, 64)
        .expect("3x determinism check must pass");
    assert_eq!(report.state_digest.len(), 64);
}

#[test]
fn sabotage_under_occupied_capacity_output_is_caught() {
    let commit_code_hash = Byte32::new([0x55; 32]);
    let payout_code_hash = Byte32::new([0x33; 32]);

    // Build a valid Terminal witness (`other_slot == [0;20]`, `pending_htlc_count == 0`).
    let mut witness = XUDT_COMPATIBLE_WITNESS.to_vec();
    witness.push(1); // unlock_count
    witness.push(0); // pending_htlc_count
    witness.extend_from_slice(&[0u8; 20]); // remote_pkh == 0
    witness.extend_from_slice(&0u128.to_le_bytes()); // remote_amount == 0
    witness.extend_from_slice(&[0x22u8; 20]); // local_pkh
    witness.extend_from_slice(&200_0000_0000u128.to_le_bytes()); // local_amount
    let body_hash = blake2b_256(&witness[17..]);
    witness.push(0xFF);
    witness.push(0x00);
    witness.extend_from_slice(&[0xAAu8; 65]);

    let mut args = [0x11u8; 58];
    args[36..56].copy_from_slice(&body_hash[..20]);
    args[56] = 0x00;
    args[57] = ChannelFeatures::V2.bits();
    let input_cell = CellOutput::new_builder()
        .capacity(200_0000_0000u64)
        .lock(
            Script::new_builder()
                .code_hash(commit_code_hash.clone())
                .args(args.pack())
                .build(),
        )
        .build();

    // Sabotage: emit a payout cell with capacity = 1 shannon (< 61 CKB occupied_capacity).
    let bad_tx = TransactionBuilder::default()
        .input(CellInput::new(OutPoint::default(), 0))
        .output(
            CellOutput::new_builder()
                .capacity(1u64)
                .lock(
                    Script::new_builder()
                        .code_hash(payout_code_hash)
                        .args([0x44u8; 20].pack())
                        .build(),
                )
                .build(),
        )
        .output_data(Bytes::default())
        .witness(ckb_types::bytes::Bytes::from(witness).pack())
        .build();

    let coverage = CoverageTracker::default();
    let err = verify_settlement_step(
        Hash256::from(bad_tx.hash()),
        &input_cell,
        &[],
        &bad_tx,
        &commit_code_hash,
        SimSettlementTransition::Terminal,
        &BTreeSet::new(),
        &coverage,
    )
    .expect_err("under-capacity output cell must be caught");
    assert!(
        err.to_string().contains("occupied_capacity"),
        "unexpected error: {err}"
    );
}

#[test]
fn sabotage_udt_inflation_is_caught() {
    let commit_code_hash = Byte32::new([0x55; 32]);
    let udt_code_hash = Byte32::new([0x77; 32]);
    let payout_code_hash = Byte32::new([0x33; 32]);

    let udt_script = Script::new_builder()
        .code_hash(udt_code_hash)
        .args([0x99u8; 32].as_slice().pack())
        .build();

    let mut witness = XUDT_COMPATIBLE_WITNESS.to_vec();
    witness.push(1);
    witness.push(0);
    witness.extend_from_slice(&[0u8; 20]);
    witness.extend_from_slice(&0u128.to_le_bytes());
    witness.extend_from_slice(&[0x22u8; 20]);
    witness.extend_from_slice(&1_000u128.to_le_bytes());
    let body_hash = blake2b_256(&witness[17..]);
    witness.push(0xFF);
    witness.push(0x00);
    witness.extend_from_slice(&[0xAAu8; 65]);

    let mut args = [0x11u8; 58];
    args[36..56].copy_from_slice(&body_hash[..20]);
    args[56] = 0x00;
    args[57] = ChannelFeatures::V2.bits();
    let input_cell = CellOutput::new_builder()
        .capacity(300_0000_0000u64)
        .lock(
            Script::new_builder()
                .code_hash(commit_code_hash.clone())
                .args(args.pack())
                .build(),
        )
        .type_(Some(udt_script.clone()).pack())
        .build();
    let input_data = 1_000u128.to_le_bytes().to_vec();

    // Sabotage: inflate output UDT amount from 1_000 to 1_001.
    let bad_tx = TransactionBuilder::default()
        .input(CellInput::new(OutPoint::default(), 0))
        .output(
            CellOutput::new_builder()
                .capacity(299_0000_0000u64)
                .lock(
                    Script::new_builder()
                        .code_hash(payout_code_hash)
                        .args([0x44u8; 20].pack())
                        .build(),
                )
                .type_(Some(udt_script).pack())
                .build(),
        )
        .output_data(1_001u128.to_le_bytes().to_vec().pack())
        .witness(ckb_types::bytes::Bytes::from(witness).pack())
        .build();

    let coverage = CoverageTracker::default();
    let err = verify_settlement_step(
        Hash256::from(bad_tx.hash()),
        &input_cell,
        &input_data,
        &bad_tx,
        &commit_code_hash,
        SimSettlementTransition::Terminal,
        &BTreeSet::new(),
        &coverage,
    )
    .expect_err("UDT inflation must be caught");
    assert!(
        err.to_string().contains("UDT conservation violated"),
        "unexpected error: {err}"
    );
}
