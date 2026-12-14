use ckb_types::{
    core::TransactionView,
    packed::{Bytes, CellInput, CellOutput, OutPoint, Script},
    prelude::*,
};
use fiber_types::{channel_v2_validation::XUDT_COMPATIBLE_WITNESS, ChannelFeatures};

use super::{
    verify_settlement_template, CheckedTx, CheckedTxKind, SettlementTxInvariantContext,
    REVOCATION_WITNESS_LEN,
};

fn valid_output(capacity: u64, lock_args: Vec<u8>) -> CellOutput {
    CellOutput::new_builder()
        .capacity(capacity)
        .lock(Script::new_builder().args(lock_args.pack()).build())
        .build()
}

fn minimal_valid_tx(outputs: Vec<CellOutput>, witness: Option<Vec<u8>>) -> TransactionView {
    let mut builder = TransactionView::new_advanced_builder().input(
        CellInput::new_builder()
            .previous_output(OutPoint::default())
            .build(),
    );
    for output in outputs {
        builder = builder.output(output).output_data(Bytes::default());
    }
    if let Some(witness) = witness {
        builder = builder.witness(witness.pack());
    }
    builder.build()
}

fn build_htlc_bytes(is_offered: bool, expiry_secs: u64) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(65 + ChannelFeatures::PAYMENT_HASH_LEN);
    bytes.push(if is_offered { 0x00 } else { 0x01 });
    bytes.extend_from_slice(&100_000_000_000u128.to_le_bytes());
    bytes.extend_from_slice(&vec![0xAB; ChannelFeatures::PAYMENT_HASH_LEN]);
    bytes.extend_from_slice(&[0x11; 20]); // remote_htlc_pubkey_hash
    bytes.extend_from_slice(&[0x22; 20]); // local_htlc_pubkey_hash
    let absolute_timestamp_since = (0x40u64 << 56) | expiry_secs;
    bytes.extend_from_slice(&absolute_timestamp_since.to_le_bytes());
    bytes
}

fn build_settlement_witness(
    htlcs: &[Vec<u8>],
    remote_settled: bool,
    local_settled: bool,
    unlock_types: &[u8],
) -> Vec<u8> {
    let mut witness = Vec::new();
    witness.extend_from_slice(&XUDT_COMPATIBLE_WITNESS);
    witness.push(0x01); // settlement marker
    witness.push(htlcs.len() as u8);
    for htlc in htlcs {
        witness.extend_from_slice(htlc);
    }
    if remote_settled {
        witness.extend_from_slice(&[0u8; 36]);
    } else {
        witness.extend_from_slice(&[0xAA; 20]);
        witness.extend_from_slice(&50_000_000_000u128.to_le_bytes());
    }
    if local_settled {
        witness.extend_from_slice(&[0u8; 36]);
    } else {
        witness.extend_from_slice(&[0xBB; 20]);
        witness.extend_from_slice(&50_000_000_000u128.to_le_bytes());
    }
    for &unlock_type in unlock_types {
        witness.push(unlock_type);
        witness.push(0x00); // with_preimage = false
        witness.extend_from_slice(&[0u8; 65]);
    }
    witness
}

#[test]
fn verify_common_rejects_empty_or_under_capacity_outputs() {
    let empty_tx = TransactionView::new_advanced_builder().build();
    assert!(CheckedTx::verify_funding(empty_tx.clone()).is_err());
    assert!(CheckedTx::verify_commitment(empty_tx).is_err());

    let dust_tx = minimal_valid_tx(vec![valid_output(1_000, vec![0u8; 20])], None);
    let err = CheckedTx::verify_funding(dust_tx).unwrap_err();
    assert_eq!(err.kind, CheckedTxKind::Funding);
    assert!(err.reason.contains("occupied capacity"));
}

#[test]
fn verify_commitment_checks_initial_lock_args() {
    let mut valid_args = vec![0u8; 58];
    valid_args[56] = 0x00;
    let ok_tx = minimal_valid_tx(vec![valid_output(200_000_000_000, valid_args)], None);
    let checked = CheckedTx::verify_commitment(ok_tx).expect("valid commitment");
    assert_eq!(checked.kind(), CheckedTxKind::Commitment);

    let mut derived_args = vec![0u8; 58];
    derived_args[56] = 0x01;
    let bad_flag_tx = minimal_valid_tx(vec![valid_output(200_000_000_000, derived_args)], None);
    assert!(CheckedTx::verify_commitment(bad_flag_tx).is_err());

    let bad_len_tx = minimal_valid_tx(vec![valid_output(200_000_000_000, vec![0u8; 20])], None);
    assert!(CheckedTx::verify_commitment(bad_len_tx).is_err());
}

#[test]
fn verify_revocation_checks_witness_format() {
    let mut good_witness = vec![0u8; REVOCATION_WITNESS_LEN];
    good_witness[..16].copy_from_slice(&XUDT_COMPATIBLE_WITNESS);
    good_witness[16] = 0x00;
    let ok_tx = minimal_valid_tx(
        vec![valid_output(200_000_000_000, vec![0u8; 20])],
        Some(good_witness),
    );
    let checked = CheckedTx::verify_revocation(ok_tx).expect("valid revocation");
    assert_eq!(checked.kind(), CheckedTxKind::Revocation);

    let mut bad_marker = vec![0u8; REVOCATION_WITNESS_LEN];
    bad_marker[..16].copy_from_slice(&XUDT_COMPATIBLE_WITNESS);
    bad_marker[16] = 0x01;
    let bad_tx = minimal_valid_tx(
        vec![valid_output(200_000_000_000, vec![0u8; 20])],
        Some(bad_marker),
    );
    assert!(CheckedTx::verify_revocation(bad_tx).is_err());
}

#[test]
fn verify_settlement_enforces_two_parties_all_settled_safety() {
    let two_outputs = || {
        vec![
            valid_output(200_000_000_000, vec![0u8; 58]),
            valid_output(200_000_000_000, vec![0u8; 20]),
        ]
    };

    for for_remote in [true, false] {
        let party_unlock = if for_remote { 0xFF } else { 0xFE };
        let local_refundable_htlc = build_htlc_bytes(for_remote, 100);
        let counterparty_refundable_htlc = build_htlc_bytes(!for_remote, 100);

        // 1. Expired locally-refundable TLC + unsettled counterparty -> MUST fail.
        let tx = minimal_valid_tx(
            two_outputs(),
            Some(build_settlement_witness(
                &[local_refundable_htlc.clone()],
                false,
                false,
                &[party_unlock],
            )),
        );
        assert!(CheckedTx::verify_settlement(
            tx,
            SettlementTxInvariantContext {
                for_remote,
                current_time: 150_000,
                expected_pending_tlc_count: 1,
                has_verified_preimage: |_| false,
            },
        )
        .is_err());

        // 2. Same TLC, but counterparty already settled (terminal sweep) -> OK even with 1 output.
        let terminal_tx = minimal_valid_tx(
            vec![valid_output(200_000_000_000, vec![0u8; 20])],
            Some(build_settlement_witness(
                &[local_refundable_htlc],
                for_remote,
                !for_remote,
                &[party_unlock],
            )),
        );
        assert!(CheckedTx::verify_settlement(
            terminal_tx,
            SettlementTxInvariantContext {
                for_remote,
                current_time: 150_000,
                expected_pending_tlc_count: 1,
                has_verified_preimage: |_| false,
            },
        )
        .is_ok());

        // 3. Expired counterparty-refundable TLC WITH verified preimage -> MUST fail.
        let tx_with_preimage = minimal_valid_tx(
            two_outputs(),
            Some(build_settlement_witness(
                &[counterparty_refundable_htlc.clone()],
                false,
                false,
                &[party_unlock],
            )),
        );
        assert!(CheckedTx::verify_settlement(
            tx_with_preimage,
            SettlementTxInvariantContext {
                for_remote,
                current_time: 150_000,
                expected_pending_tlc_count: 1,
                has_verified_preimage: |_| true,
            },
        )
        .is_err());

        // 4. Unexpired counterparty-refundable TLC WITHOUT preimage -> MUST fail.
        let tx_unexpired = minimal_valid_tx(
            two_outputs(),
            Some(build_settlement_witness(
                &[counterparty_refundable_htlc.clone()],
                false,
                false,
                &[party_unlock],
            )),
        );
        assert!(CheckedTx::verify_settlement(
            tx_unexpired,
            SettlementTxInvariantContext {
                for_remote,
                current_time: 50_000,
                expected_pending_tlc_count: 1,
                has_verified_preimage: |_| false,
            },
        )
        .is_err());

        // 5. Expired counterparty-refundable TLC WITHOUT preimage -> OK.
        let tx_safe = minimal_valid_tx(
            two_outputs(),
            Some(build_settlement_witness(
                &[counterparty_refundable_htlc],
                false,
                false,
                &[party_unlock],
            )),
        );
        assert!(CheckedTx::verify_settlement(
            tx_safe,
            SettlementTxInvariantContext {
                for_remote,
                current_time: 150_000,
                expected_pending_tlc_count: 1,
                has_verified_preimage: |_| false,
            },
        )
        .is_ok());
    }

    // 6. Unsigned small-TLC template (< 41 CKB payout) passes verify_settlement_template.
    let small_tlc_tx = minimal_valid_tx(
        vec![
            valid_output(200_000_000_000, vec![0u8; 58]),
            valid_output(1_000_000_000, vec![]),
        ],
        Some(build_settlement_witness(
            &[build_htlc_bytes(false, 100)],
            false,
            false,
            &[0],
        )),
    );
    assert!(verify_settlement_template(
        &small_tlc_tx,
        &SettlementTxInvariantContext {
            for_remote: true,
            current_time: 150_000,
            expected_pending_tlc_count: 1,
            has_verified_preimage: |_| true,
        },
    )
    .is_ok());
}
