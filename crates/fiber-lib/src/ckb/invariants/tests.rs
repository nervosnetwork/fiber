use ckb_sdk::{Since, SinceType};
use ckb_types::{
    core::{Capacity, EpochNumberWithFraction, TransactionView},
    packed::{Byte32, Bytes, CellDep, CellInput, CellOutput, OutPoint, Script},
    prelude::*,
};
use fiber_types::{channel_v2_validation::XUDT_COMPATIBLE_WITNESS, ChannelFeatures};

use super::{
    verify_settlement_template, CheckedTx, CheckedTxKind, SettlementTxInvariantContext,
    FUNDING_LOCK_WITNESS_LEN, REVOCATION_WITNESS_LEN,
};

fn valid_delay_epoch_bytes() -> [u8; 8] {
    Since::new(
        SinceType::EpochNumberWithFraction,
        EpochNumberWithFraction::new(3, 0, 1).full_value(),
        true,
    )
    .value()
    .to_le_bytes()
}

fn valid_commitment_args(derived: bool) -> Vec<u8> {
    let mut args = vec![0u8; 58];
    args[20..28].copy_from_slice(&valid_delay_epoch_bytes());
    args[56] = if derived { 0x01 } else { 0x00 };
    args[57] = ChannelFeatures::V2.bits();
    args
}

fn udt_type_script() -> Script {
    Script::new_builder()
        .code_hash(Byte32::from([0x77; 32]))
        .args(vec![0x55u8; 32].pack())
        .build()
}

fn valid_output(capacity: u64, lock_args: Vec<u8>) -> CellOutput {
    CellOutput::new_builder()
        .capacity(capacity)
        .lock(Script::new_builder().args(lock_args.pack()).build())
        .build()
}

fn valid_udt_output(capacity: u64, lock_args: Vec<u8>) -> CellOutput {
    CellOutput::new_builder()
        .capacity(capacity)
        .lock(Script::new_builder().args(lock_args.pack()).build())
        .type_(Some(udt_type_script()).pack())
        .build()
}

fn minimal_tx(
    inputs: Vec<CellInput>,
    outputs: Vec<(CellOutput, Vec<u8>)>,
    witness: Option<Vec<u8>>,
) -> TransactionView {
    let mut builder = TransactionView::new_advanced_builder();
    for input in inputs {
        builder = builder.input(input);
    }
    for (output, data) in outputs {
        builder = builder.output(output).output_data(data.pack());
    }
    if let Some(witness) = witness {
        builder = builder.witness(witness.pack());
    }
    builder.build()
}

fn default_input(since: u64) -> CellInput {
    CellInput::new_builder()
        .previous_output(OutPoint::default())
        .since(since)
        .build()
}

fn valid_funding_witness() -> Vec<u8> {
    let mut witness = vec![0x11; FUNDING_LOCK_WITNESS_LEN];
    witness[..16].copy_from_slice(&XUDT_COMPATIBLE_WITNESS);
    witness
}

fn build_htlc_bytes(is_offered: bool, amount: u128, expiry_secs: u64) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(65 + ChannelFeatures::PAYMENT_HASH_LEN);
    bytes.push(if is_offered { 0x00 } else { 0x01 });
    bytes.extend_from_slice(&amount.to_le_bytes());
    bytes.extend_from_slice(&vec![0xAB; ChannelFeatures::PAYMENT_HASH_LEN]);
    bytes.extend_from_slice(&[0x11; 20]); // remote_htlc_pubkey_hash
    bytes.extend_from_slice(&[0x22; 20]); // local_htlc_pubkey_hash
    let absolute_timestamp_since = (0x40u64 << 56) | expiry_secs;
    bytes.extend_from_slice(&absolute_timestamp_since.to_le_bytes());
    bytes
}

fn build_settlement_witness(
    htlcs: &[Vec<u8>],
    remote_amount: Option<u128>,
    local_amount: Option<u128>,
    unlocks: &[(u8, u8, bool)], // (unlock_type, with_preimage, non_zero_sig)
) -> Vec<u8> {
    let mut witness = Vec::new();
    witness.extend_from_slice(&XUDT_COMPATIBLE_WITNESS);
    witness.push(0x01); // settlement marker
    witness.push(htlcs.len() as u8);
    for htlc in htlcs {
        witness.extend_from_slice(htlc);
    }
    match remote_amount {
        None => witness.extend_from_slice(&[0u8; 36]),
        Some(amt) => {
            witness.extend_from_slice(&[0xAA; 20]);
            witness.extend_from_slice(&amt.to_le_bytes());
        }
    }
    match local_amount {
        None => witness.extend_from_slice(&[0u8; 36]),
        Some(amt) => {
            witness.extend_from_slice(&[0xBB; 20]);
            witness.extend_from_slice(&amt.to_le_bytes());
        }
    }
    for &(unlock_type, with_preimage, non_zero_sig) in unlocks {
        witness.push(unlock_type);
        witness.push(with_preimage);
        witness.extend_from_slice(&[if non_zero_sig { 0x42 } else { 0x00 }; 65]);
        if with_preimage == 1 {
            witness.extend_from_slice(&[0x99; 32]);
        }
    }
    witness
}

#[test]
fn verify_common_rejects_empty_dust_duplicate_inputs_and_cell_deps() {
    let empty_tx = TransactionView::new_advanced_builder().build();
    assert!(CheckedTx::verify_funding(empty_tx.clone()).is_err());
    assert!(CheckedTx::verify_commitment(empty_tx).is_err());

    let dust_tx = minimal_tx(
        vec![default_input(0)],
        vec![(valid_output(1_000, vec![0u8; 20]), vec![])],
        None,
    );
    let err = CheckedTx::verify_funding(dust_tx).unwrap_err();
    assert_eq!(err.kind, CheckedTxKind::Funding);
    assert!(err.reason.contains("occupied capacity"));

    // Duplicate inputs rejected.
    let dup_input_tx = minimal_tx(
        vec![default_input(0), default_input(0)],
        vec![(valid_output(200_000_000_000, vec![0u8; 20]), vec![])],
        None,
    );
    assert!(CheckedTx::verify_funding(dup_input_tx)
        .unwrap_err()
        .reason
        .contains("duplicate input"));

    // Duplicate cell_deps rejected.
    let dup_dep_tx = TransactionView::new_advanced_builder()
        .cell_dep(CellDep::default())
        .cell_dep(CellDep::default())
        .input(default_input(0))
        .output(valid_output(200_000_000_000, vec![0u8; 20]))
        .output_data(Bytes::default())
        .build();
    assert!(CheckedTx::verify_funding(dup_dep_tx)
        .unwrap_err()
        .reason
        .contains("duplicate cell_dep"));
}

#[test]
fn verify_funding_checks_20_byte_args_and_asset_data_layout() {
    let ok_tx = minimal_tx(
        vec![default_input(0)],
        vec![(valid_output(200_000_000_000, vec![0u8; 20]), vec![])],
        None,
    );
    assert!(CheckedTx::verify_funding(ok_tx).is_ok());

    // < 20 bytes would panic in funding-lock on spend.
    let short_args = minimal_tx(
        vec![default_input(0)],
        vec![(valid_output(200_000_000_000, vec![0u8; 19]), vec![])],
        None,
    );
    assert!(CheckedTx::verify_funding(short_args).is_err());

    // UDT output with < 16 bytes of data rejected.
    let short_udt_data = minimal_tx(
        vec![default_input(0)],
        vec![(valid_udt_output(200_000_000_000, vec![0u8; 20]), vec![1; 8])],
        None,
    );
    assert!(CheckedTx::verify_funding(short_udt_data).is_err());
}

#[test]
fn verify_commitment_checks_args_delay_epoch_since_and_single_output() {
    let ok_tx = minimal_tx(
        vec![default_input(0)],
        vec![(
            valid_output(200_000_000_000, valid_commitment_args(false)),
            vec![],
        )],
        Some(valid_funding_witness()),
    );
    let checked = CheckedTx::verify_commitment(ok_tx).expect("valid commitment");
    assert_eq!(checked.kind(), CheckedTxKind::Commitment);

    // Derived 0x01 flag rejected on initial commitment tx.
    let bad_flag_tx = minimal_tx(
        vec![default_input(0)],
        vec![(
            valid_output(200_000_000_000, valid_commitment_args(true)),
            vec![],
        )],
        Some(valid_funding_witness()),
    );
    assert!(CheckedTx::verify_commitment(bad_flag_tx).is_err());

    // Zero / invalid delay_epoch (length == 0 would divide-by-zero in commitment-lock) rejected.
    let mut bad_delay_args = valid_commitment_args(false);
    bad_delay_args[20..28].fill(0);
    let bad_delay_tx = minimal_tx(
        vec![default_input(0)],
        vec![(valid_output(200_000_000_000, bad_delay_args), vec![])],
        Some(valid_funding_witness()),
    );
    assert!(CheckedTx::verify_commitment(bad_delay_tx).is_err());

    // Non-zero input[0].since rejected.
    let timelocked_tx = minimal_tx(
        vec![default_input(1)],
        vec![(
            valid_output(200_000_000_000, valid_commitment_args(false)),
            vec![],
        )],
        Some(valid_funding_witness()),
    );
    assert!(CheckedTx::verify_commitment(timelocked_tx).is_err());

    // Extra output rejected.
    let two_output_tx = minimal_tx(
        vec![default_input(0)],
        vec![
            (
                valid_output(200_000_000_000, valid_commitment_args(false)),
                vec![],
            ),
            (valid_output(100_000_000_000, vec![0u8; 20]), vec![]),
        ],
        Some(valid_funding_witness()),
    );
    assert!(CheckedTx::verify_commitment(two_output_tx).is_err());
}

#[test]
fn verify_cooperative_close_checks_two_homogeneous_outputs() {
    let ok_tx = minimal_tx(
        vec![default_input(0)],
        vec![
            (valid_output(100_000_000_000, vec![1u8; 20]), vec![]),
            (valid_output(100_000_000_000, vec![2u8; 20]), vec![]),
        ],
        Some(valid_funding_witness()),
    );
    assert!(CheckedTx::verify_cooperative_close(ok_tx).is_ok());

    // Mismatched type scripts (one UDT, one plain CKB) rejected.
    let mismatched_tx = minimal_tx(
        vec![default_input(0)],
        vec![
            (
                valid_udt_output(200_000_000_000, vec![1u8; 20]),
                100u128.to_le_bytes().to_vec(),
            ),
            (valid_output(100_000_000_000, vec![2u8; 20]), vec![]),
        ],
        Some(valid_funding_witness()),
    );
    assert!(CheckedTx::verify_cooperative_close(mismatched_tx).is_err());

    // Single output rejected.
    let single_output_tx = minimal_tx(
        vec![default_input(0)],
        vec![(valid_output(100_000_000_000, vec![1u8; 20]), vec![])],
        Some(valid_funding_witness()),
    );
    assert!(CheckedTx::verify_cooperative_close(single_output_tx).is_err());
}

#[test]
fn verify_revocation_checks_since_witness_and_nonzero_sig() {
    let mut good_witness = vec![0x33u8; REVOCATION_WITNESS_LEN];
    good_witness[..16].copy_from_slice(&XUDT_COMPATIBLE_WITNESS);
    good_witness[16] = 0x00;
    let ok_tx = minimal_tx(
        vec![default_input(0)],
        vec![(valid_output(200_000_000_000, vec![0u8; 20]), vec![])],
        Some(good_witness.clone()),
    );
    let checked = CheckedTx::verify_revocation(ok_tx).expect("valid revocation");
    assert_eq!(checked.kind(), CheckedTxKind::Revocation);

    // Non-zero since on revocation input[0] rejected.
    let timelocked_tx = minimal_tx(
        vec![default_input(10)],
        vec![(valid_output(200_000_000_000, vec![0u8; 20]), vec![])],
        Some(good_witness),
    );
    assert!(CheckedTx::verify_revocation(timelocked_tx).is_err());

    // Zeroed signature rejected.
    let mut zero_sig = vec![0x33u8; REVOCATION_WITNESS_LEN];
    zero_sig[..16].copy_from_slice(&XUDT_COMPATIBLE_WITNESS);
    zero_sig[16] = 0x00;
    zero_sig[REVOCATION_WITNESS_LEN - 64..].fill(0);
    let zero_sig_tx = minimal_tx(
        vec![default_input(0)],
        vec![(valid_output(200_000_000_000, vec![0u8; 20]), vec![])],
        Some(zero_sig),
    );
    assert!(CheckedTx::verify_revocation(zero_sig_tx).is_err());
}

#[test]
fn verify_settlement_enforces_two_parties_all_settled_safety() {
    let input_cell = valid_output(200_000_000_000, valid_commitment_args(false));
    let two_outputs = || {
        vec![
            (
                valid_output(150_000_000_000, valid_commitment_args(true)),
                vec![],
            ),
            (valid_output(49_999_000_000, vec![0u8; 20]), vec![]),
        ]
    };

    for for_remote in [true, false] {
        let party_unlock = if for_remote { 0xFF } else { 0xFE };
        let local_refundable_htlc = build_htlc_bytes(for_remote, 100_000_000_000, 100);
        let counterparty_refundable_htlc = build_htlc_bytes(!for_remote, 100_000_000_000, 100);

        // 1. Expired locally-refundable TLC + unsettled counterparty -> MUST fail.
        let tx = minimal_tx(
            vec![default_input(0)],
            two_outputs(),
            Some(build_settlement_witness(
                &[local_refundable_htlc.clone()],
                Some(50_000_000_000),
                Some(50_000_000_000),
                &[(party_unlock, 0, true)],
            )),
        );
        assert!(CheckedTx::verify_settlement(
            tx,
            SettlementTxInvariantContext {
                for_remote,
                current_time: 150_000,
                expected_pending_tlc_count: 1,
                input_output: &input_cell,
                input_data: &[],
                has_verified_preimage: |_| false,
            },
        )
        .is_err());

        // 2. Same TLC, but counterparty already settled (terminal sweep) -> OK even with 1 output.
        let terminal_tx = minimal_tx(
            vec![default_input(0)],
            vec![(valid_output(199_999_000_000, vec![0u8; 20]), vec![])],
            Some(build_settlement_witness(
                &[local_refundable_htlc],
                (!for_remote).then_some(50_000_000_000),
                for_remote.then_some(50_000_000_000),
                &[(party_unlock, 0, true)],
            )),
        );
        assert!(CheckedTx::verify_settlement(
            terminal_tx,
            SettlementTxInvariantContext {
                for_remote,
                current_time: 150_000,
                expected_pending_tlc_count: 1,
                input_output: &input_cell,
                input_data: &[],
                has_verified_preimage: |_| false,
            },
        )
        .is_ok());

        // 3. Expired counterparty-refundable TLC WITH verified preimage -> MUST fail.
        let tx_with_preimage = minimal_tx(
            vec![default_input(0)],
            two_outputs(),
            Some(build_settlement_witness(
                &[counterparty_refundable_htlc.clone()],
                Some(50_000_000_000),
                Some(50_000_000_000),
                &[(party_unlock, 0, true)],
            )),
        );
        assert!(CheckedTx::verify_settlement(
            tx_with_preimage,
            SettlementTxInvariantContext {
                for_remote,
                current_time: 150_000,
                expected_pending_tlc_count: 1,
                input_output: &input_cell,
                input_data: &[],
                has_verified_preimage: |_| true,
            },
        )
        .is_err());

        // 4. Unexpired counterparty-refundable TLC WITHOUT preimage -> MUST fail.
        let tx_unexpired = minimal_tx(
            vec![default_input(0)],
            two_outputs(),
            Some(build_settlement_witness(
                &[counterparty_refundable_htlc.clone()],
                Some(50_000_000_000),
                Some(50_000_000_000),
                &[(party_unlock, 0, true)],
            )),
        );
        assert!(CheckedTx::verify_settlement(
            tx_unexpired,
            SettlementTxInvariantContext {
                for_remote,
                current_time: 50_000,
                expected_pending_tlc_count: 1,
                input_output: &input_cell,
                input_data: &[],
                has_verified_preimage: |_| false,
            },
        )
        .is_err());

        // 5. Expired counterparty-refundable TLC WITHOUT preimage -> OK.
        let tx_safe = minimal_tx(
            vec![default_input(0)],
            two_outputs(),
            Some(build_settlement_witness(
                &[counterparty_refundable_htlc],
                Some(50_000_000_000),
                Some(50_000_000_000),
                &[(party_unlock, 0, true)],
            )),
        );
        assert!(CheckedTx::verify_settlement(
            tx_safe,
            SettlementTxInvariantContext {
                for_remote,
                current_time: 150_000,
                expected_pending_tlc_count: 1,
                input_output: &input_cell,
                input_data: &[],
                has_verified_preimage: |_| false,
            },
        )
        .is_ok());
    }
}

#[test]
fn verify_settlement_enforces_p0_udt_conservation_since_mode_and_underflow() {
    // 1. Preimage unlock MUST NOT carry an absolute-timestamp input since (C-P0-4).
    let ckb_input = valid_output(200_000_000_000, valid_commitment_args(false));
    let preimage_htlc = build_htlc_bytes(false, 100_000_000_000, 100);
    let abs_ts_input = CellInput::new_builder()
        .previous_output(OutPoint::new(Byte32::from([1u8; 32]), 0))
        .since((0x40u64 << 56) | 200)
        .build();
    let bad_preimage_since_tx = minimal_tx(
        vec![default_input(0), abs_ts_input],
        vec![
            (
                valid_output(100_000_000_000, valid_commitment_args(true)),
                vec![],
            ),
            (valid_output(99_999_000_000, vec![0u8; 20]), vec![]),
        ],
        Some(build_settlement_witness(
            &[preimage_htlc.clone()],
            Some(50_000_000_000),
            Some(50_000_000_000),
            &[(0, 1, true)],
        )),
    );
    assert!(CheckedTx::verify_settlement(
        bad_preimage_since_tx,
        SettlementTxInvariantContext {
            for_remote: true,
            current_time: 150_000,
            expected_pending_tlc_count: 1,
            input_output: &ckb_input,
            input_data: &[],
            has_verified_preimage: |_| true,
        },
    )
    .unwrap_err()
    .reason
    .contains("absolute-timestamp"));

    // 2. UDT settlement: silent UDT burn rejected (C-P0-1) and excess CKB on party settlement rejected (C-P0-3).
    let udt_input = valid_udt_output(300_000_000_000, valid_commitment_args(false));
    let udt_input_data = 1_000u128.to_le_bytes();
    let udt_successor_min_cap = valid_udt_output(0, valid_commitment_args(true))
        .occupied_capacity(Capacity::bytes(16).unwrap())
        .unwrap()
        .as_u64();

    // Burn 100 UDT (outputs sum to 900 instead of 1000) -> rejected.
    let udt_burn_tx = minimal_tx(
        vec![default_input(0)],
        vec![
            (
                valid_udt_output(udt_successor_min_cap, valid_commitment_args(true)),
                500u128.to_le_bytes().to_vec(),
            ),
            (
                valid_udt_output(200_000_000_000, vec![0u8; 20]),
                400u128.to_le_bytes().to_vec(),
            ),
        ],
        Some(build_settlement_witness(
            &[],
            Some(500),
            Some(500),
            &[(0xFF, 0, true)],
        )),
    );
    assert!(CheckedTx::verify_settlement(
        udt_burn_tx,
        SettlementTxInvariantContext {
            for_remote: true,
            current_time: 150_000,
            expected_pending_tlc_count: 0,
            input_output: &udt_input,
            input_data: &udt_input_data,
            has_verified_preimage: |_| false,
        },
    )
    .unwrap_err()
    .reason
    .contains("UDT settlement outputs sum"));

    // Party settlement on UDT leaving excess CKB in successor cell -> rejected (C-P0-3).
    let udt_excess_ckb_tx = minimal_tx(
        vec![default_input(0)],
        vec![
            (
                valid_udt_output(
                    udt_successor_min_cap + 10_000_000_000,
                    valid_commitment_args(true),
                ),
                500u128.to_le_bytes().to_vec(),
            ),
            (
                valid_udt_output(200_000_000_000, vec![0u8; 20]),
                500u128.to_le_bytes().to_vec(),
            ),
        ],
        Some(build_settlement_witness(
            &[],
            Some(500),
            Some(500),
            &[(0xFF, 0, true)],
        )),
    );
    assert!(CheckedTx::verify_settlement(
        udt_excess_ckb_tx,
        SettlementTxInvariantContext {
            for_remote: true,
            current_time: 150_000,
            expected_pending_tlc_count: 0,
            input_output: &udt_input,
            input_data: &udt_input_data,
            has_verified_preimage: |_| false,
        },
    )
    .unwrap_err()
    .reason
    .contains("min occupied capacity"));

    // 3. Unsigned small-TLC template (< 41 CKB payout, zero signature) passes verify_settlement_template.
    let small_tlc = build_htlc_bytes(false, 1_000_000_000, 100);
    let small_tlc_tx = minimal_tx(
        vec![default_input(0)],
        vec![
            (
                valid_output(199_000_000_000, valid_commitment_args(true)),
                vec![],
            ),
            (valid_output(1_000_000_000, vec![]), vec![]),
        ],
        Some(build_settlement_witness(
            &[small_tlc],
            Some(50_000_000_000),
            Some(50_000_000_000),
            &[(0, 1, false)],
        )),
    );
    assert!(verify_settlement_template(
        &small_tlc_tx,
        &SettlementTxInvariantContext {
            for_remote: true,
            current_time: 150_000,
            expected_pending_tlc_count: 1,
            input_output: &ckb_input,
            input_data: &[],
            has_verified_preimage: |_| true,
        },
    )
    .is_ok());

    // Finalized verify_settlement rejects zero signature (C-P1-5).
    let zero_sig_final = minimal_tx(
        vec![default_input(0)],
        vec![
            (
                valid_output(100_000_000_000, valid_commitment_args(true)),
                vec![],
            ),
            (valid_output(99_999_000_000, vec![0u8; 20]), vec![]),
        ],
        Some(build_settlement_witness(
            &[preimage_htlc],
            Some(50_000_000_000),
            Some(50_000_000_000),
            &[(0, 1, false)],
        )),
    );
    assert!(CheckedTx::verify_settlement(
        zero_sig_final,
        SettlementTxInvariantContext {
            for_remote: true,
            current_time: 150_000,
            expected_pending_tlc_count: 1,
            input_output: &ckb_input,
            input_data: &[],
            has_verified_preimage: |_| true,
        },
    )
    .unwrap_err()
    .reason
    .contains("zero signature"));
}
