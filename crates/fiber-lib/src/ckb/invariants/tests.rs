use ckb_hash::blake2b_256;
use ckb_sdk::{Since, SinceType};
use ckb_types::{
    core::{Capacity, EpochNumberWithFraction, TransactionView},
    packed::{Byte32, Bytes, CellDep, CellInput, CellOutput, OutPoint, Script},
    prelude::*,
};
use fiber_types::{channel_v2_validation::XUDT_COMPATIBLE_WITNESS, ChannelFeatures, HashAlgorithm};
use secp256k1::{Keypair, SecretKey, SECP256K1};

use crate::utils::tx::compute_tx_message;

use super::{
    verify_settlement_template, CheckedTx, CheckedTxKind, SettlementTxInvariantContext,
    FUNDING_LOCK_WITNESS_LEN, REVOCATION_WITNESS_LEN,
};

const TEST_PREIMAGE: [u8; 32] = [0x99; 32];

fn delay_epoch_since(number: u64, index: u64, length: u64) -> u64 {
    Since::new(
        SinceType::EpochNumberWithFraction,
        EpochNumberWithFraction::new(number, index, length).full_value(),
        true,
    )
    .value()
}

fn valid_delay_epoch_bytes() -> [u8; 8] {
    delay_epoch_since(3, 0, 1).to_le_bytes()
}

fn valid_commitment_args(derived: bool) -> Vec<u8> {
    let mut args = vec![0u8; 58];
    args[20..28].copy_from_slice(&valid_delay_epoch_bytes());
    args[56] = if derived { 0x01 } else { 0x00 };
    args[57] = ChannelFeatures::V2.bits();
    args
}

fn commitment_args_with_hash(derived: bool, witness_hash: &[u8; 32]) -> Vec<u8> {
    let mut args = valid_commitment_args(derived);
    args[36..56].copy_from_slice(&witness_hash[0..20]);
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

fn sign_funding_tx(tx: TransactionView) -> TransactionView {
    let sk = SecretKey::from_slice(&[0x11; 32]).expect("valid secret key");
    let keypair = Keypair::from_secret_key(SECP256K1, &sk);
    let (xonly, _) = keypair.x_only_public_key();
    let msg = compute_tx_message(&tx);
    let sig = SECP256K1.sign_schnorr_no_aux_rand(&msg, &keypair);
    let mut witness = Vec::with_capacity(FUNDING_LOCK_WITNESS_LEN);
    witness.extend_from_slice(&XUDT_COMPATIBLE_WITNESS);
    witness.extend_from_slice(&xonly.serialize());
    witness.extend_from_slice(sig.as_ref());
    tx.as_advanced_builder()
        .set_witnesses(vec![witness.pack()])
        .build()
}

fn build_htlc_bytes_with_algo(
    is_offered: bool,
    hash_algo: HashAlgorithm,
    preimage: &[u8; 32],
    amount: u128,
    expiry_secs: u64,
) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(65 + ChannelFeatures::PAYMENT_HASH_LEN);
    let mut htlc_type = if is_offered { 0x00 } else { 0x01 };
    if matches!(hash_algo, HashAlgorithm::Sha256) {
        htlc_type |= 0b0000_0010;
    }
    bytes.push(htlc_type);
    bytes.extend_from_slice(&amount.to_le_bytes());
    let digest = hash_algo.hash(preimage);
    bytes.extend_from_slice(&digest[..ChannelFeatures::PAYMENT_HASH_LEN]);
    bytes.extend_from_slice(&[0x11; 20]); // remote_htlc_pubkey_hash
    bytes.extend_from_slice(&[0x22; 20]); // local_htlc_pubkey_hash
    let absolute_timestamp_since = (0x40u64 << 56) | expiry_secs;
    bytes.extend_from_slice(&absolute_timestamp_since.to_le_bytes());
    bytes
}

fn build_htlc_bytes(is_offered: bool, amount: u128, expiry_secs: u64) -> Vec<u8> {
    build_htlc_bytes_with_algo(
        is_offered,
        HashAlgorithm::CkbHash,
        &TEST_PREIMAGE,
        amount,
        expiry_secs,
    )
}

fn settlement_state_bytes(
    htlcs: &[Vec<u8>],
    remote_amount: Option<u128>,
    local_amount: Option<u128>,
) -> Vec<u8> {
    let mut state = Vec::new();
    state.push(htlcs.len() as u8);
    for htlc in htlcs {
        state.extend_from_slice(htlc);
    }
    match remote_amount {
        None => state.extend_from_slice(&[0u8; 36]),
        Some(amt) => {
            state.extend_from_slice(&[0xAA; 20]);
            state.extend_from_slice(&amt.to_le_bytes());
        }
    }
    match local_amount {
        None => state.extend_from_slice(&[0u8; 36]),
        Some(amt) => {
            state.extend_from_slice(&[0xBB; 20]);
            state.extend_from_slice(&amt.to_le_bytes());
        }
    }
    state
}

fn build_settlement_witness_with_preimage(
    htlcs: &[Vec<u8>],
    remote_amount: Option<u128>,
    local_amount: Option<u128>,
    unlocks: &[(u8, u8, bool)], // (unlock_type, with_preimage, non_zero_sig)
    preimage: &[u8; 32],
) -> Vec<u8> {
    let mut witness = Vec::new();
    witness.extend_from_slice(&XUDT_COMPATIBLE_WITNESS);
    witness.push(0x01); // settlement marker
    witness.extend_from_slice(&settlement_state_bytes(htlcs, remote_amount, local_amount));
    for &(unlock_type, with_preimage, non_zero_sig) in unlocks {
        witness.push(unlock_type);
        witness.push(with_preimage);
        witness.extend_from_slice(&[if non_zero_sig { 0x42 } else { 0x00 }; 65]);
        if with_preimage == 1 {
            witness.extend_from_slice(preimage);
        }
    }
    witness
}

fn build_settlement_witness(
    htlcs: &[Vec<u8>],
    remote_amount: Option<u128>,
    local_amount: Option<u128>,
    unlocks: &[(u8, u8, bool)], // (unlock_type, with_preimage, non_zero_sig)
) -> Vec<u8> {
    build_settlement_witness_with_preimage(
        htlcs,
        remote_amount,
        local_amount,
        unlocks,
        &TEST_PREIMAGE,
    )
}

fn settlement_input_and_successor_args(
    htlcs: &[Vec<u8>],
    remote_amount: Option<u128>,
    local_amount: Option<u128>,
    unlocks: &[(u8, u8, bool)],
    derived_input: bool,
) -> (Vec<u8>, Vec<u8>) {
    let cur_state = settlement_state_bytes(htlcs, remote_amount, local_amount);
    let input_args = commitment_args_with_hash(derived_input, &blake2b_256(&cur_state));

    let unlocked_htlcs: std::collections::HashSet<usize> = unlocks
        .iter()
        .filter(|&&(t, _, _)| t < 0xFE)
        .map(|&(t, _, _)| usize::from(t))
        .collect();
    let remaining_htlcs: Vec<Vec<u8>> = htlcs
        .iter()
        .enumerate()
        .filter_map(|(i, h)| (!unlocked_htlcs.contains(&i)).then(|| h.clone()))
        .collect();
    let new_remote = if unlocks.iter().any(|&(t, _, _)| t == 0xFE) {
        None
    } else {
        remote_amount
    };
    let new_local = if unlocks.iter().any(|&(t, _, _)| t == 0xFF) {
        None
    } else {
        local_amount
    };
    let next_state = settlement_state_bytes(&remaining_htlcs, new_remote, new_local);
    let successor_args = commitment_args_with_hash(true, &blake2b_256(&next_state));
    (input_args, successor_args)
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
    let ok_tx = sign_funding_tx(minimal_tx(
        vec![default_input(0)],
        vec![(
            valid_output(200_000_000_000, valid_commitment_args(false)),
            vec![],
        )],
        None,
    ));
    let checked = CheckedTx::verify_commitment(ok_tx).expect("valid commitment");
    assert_eq!(checked.kind(), CheckedTxKind::Commitment);

    // Derived 0x01 flag rejected on initial commitment tx.
    let bad_flag_tx = sign_funding_tx(minimal_tx(
        vec![default_input(0)],
        vec![(
            valid_output(200_000_000_000, valid_commitment_args(true)),
            vec![],
        )],
        None,
    ));
    assert!(CheckedTx::verify_commitment(bad_flag_tx).is_err());

    // Zero / invalid delay_epoch (length == 0 would divide-by-zero in commitment-lock) rejected.
    let mut bad_delay_args = valid_commitment_args(false);
    bad_delay_args[20..28].fill(0);
    let bad_delay_tx = sign_funding_tx(minimal_tx(
        vec![default_input(0)],
        vec![(valid_output(200_000_000_000, bad_delay_args), vec![])],
        None,
    ));
    assert!(CheckedTx::verify_commitment(bad_delay_tx).is_err());

    // Relative epoch with length == 0 (0xa000_0000_0000_0001) must be rejected (B1).
    let mut zero_len_delay_args = valid_commitment_args(false);
    zero_len_delay_args[20..28].copy_from_slice(&0xa000_0000_0000_0001u64.to_le_bytes());
    let zero_len_delay_tx = sign_funding_tx(minimal_tx(
        vec![default_input(0)],
        vec![(valid_output(200_000_000_000, zero_len_delay_args), vec![])],
        None,
    ));
    assert!(CheckedTx::verify_commitment(zero_len_delay_tx)
        .unwrap_err()
        .reason
        .contains("invalid fraction"));

    // Relative epoch with reserved since bit set must be rejected (B1/B2).
    let mut reserved_delay_args = valid_commitment_args(false);
    reserved_delay_args[20..28].copy_from_slice(&0xa100_0001_0000_0001u64.to_le_bytes());
    let reserved_delay_tx = sign_funding_tx(minimal_tx(
        vec![default_input(0)],
        vec![(valid_output(200_000_000_000, reserved_delay_args), vec![])],
        None,
    ));
    assert!(CheckedTx::verify_commitment(reserved_delay_tx)
        .unwrap_err()
        .reason
        .contains("reserved since flags"));

    // Absolute EpochNumberWithFraction (0x2000_0001_0000_0003) must be rejected (B1).
    let mut abs_epoch_delay_args = valid_commitment_args(false);
    abs_epoch_delay_args[20..28].copy_from_slice(&0x2000_0001_0000_0003u64.to_le_bytes());
    let abs_epoch_delay_tx = sign_funding_tx(minimal_tx(
        vec![default_input(0)],
        vec![(valid_output(200_000_000_000, abs_epoch_delay_args), vec![])],
        None,
    ));
    assert!(CheckedTx::verify_commitment(abs_epoch_delay_tx)
        .unwrap_err()
        .reason
        .contains("must be relative"));

    // index >= length (new_unchecked(3, 1, 1)) must be rejected (B1).
    let mut bad_frac_delay_args = valid_commitment_args(false);
    let bad_frac_since = Since::new(
        SinceType::EpochNumberWithFraction,
        EpochNumberWithFraction::new_unchecked(3, 1, 1).full_value(),
        true,
    )
    .value();
    bad_frac_delay_args[20..28].copy_from_slice(&bad_frac_since.to_le_bytes());
    let bad_frac_delay_tx = sign_funding_tx(minimal_tx(
        vec![default_input(0)],
        vec![(valid_output(200_000_000_000, bad_frac_delay_args), vec![])],
        None,
    ));
    assert!(CheckedTx::verify_commitment(bad_frac_delay_tx)
        .unwrap_err()
        .reason
        .contains("invalid fraction"));

    // Appending a CellDep after signing MUST still pass (G5: compute_tx_message empties cell_deps).
    let signed_with_extra_dep = sign_funding_tx(minimal_tx(
        vec![default_input(0)],
        vec![(
            valid_output(200_000_000_000, valid_commitment_args(false)),
            vec![],
        )],
        None,
    ))
    .as_advanced_builder()
    .cell_dep(CellDep::default())
    .build();
    assert!(CheckedTx::verify_commitment(signed_with_extra_dep).is_ok());

    // Non-zero input[0].since rejected.
    let timelocked_tx = sign_funding_tx(minimal_tx(
        vec![default_input(1)],
        vec![(
            valid_output(200_000_000_000, valid_commitment_args(false)),
            vec![],
        )],
        None,
    ));
    assert!(CheckedTx::verify_commitment(timelocked_tx).is_err());

    // Extra output rejected.
    let two_output_tx = sign_funding_tx(minimal_tx(
        vec![default_input(0)],
        vec![
            (
                valid_output(200_000_000_000, valid_commitment_args(false)),
                vec![],
            ),
            (valid_output(100_000_000_000, vec![0u8; 20]), vec![]),
        ],
        None,
    ));
    assert!(CheckedTx::verify_commitment(two_output_tx).is_err());

    // Zeroed pubkey, zeroed signature, and forged Schnorr signature rejected (G5).
    let unsigned_base = minimal_tx(
        vec![default_input(0)],
        vec![(
            valid_output(200_000_000_000, valid_commitment_args(false)),
            vec![],
        )],
        None,
    );
    let mut zero_pubkey_wit = vec![0x11; FUNDING_LOCK_WITNESS_LEN];
    zero_pubkey_wit[..16].copy_from_slice(&XUDT_COMPATIBLE_WITNESS);
    zero_pubkey_wit[16..48].fill(0);
    let zero_pubkey_tx = unsigned_base
        .as_advanced_builder()
        .set_witnesses(vec![zero_pubkey_wit.pack()])
        .build();
    assert!(CheckedTx::verify_commitment(zero_pubkey_tx)
        .unwrap_err()
        .reason
        .contains("zeroed pubkey or signature"));

    let mut forged_wit = sign_funding_tx(unsigned_base.clone())
        .witnesses()
        .get(0)
        .unwrap()
        .raw_data()
        .to_vec();
    forged_wit[60] ^= 0x01;
    let forged_tx = unsigned_base
        .as_advanced_builder()
        .set_witnesses(vec![forged_wit.pack()])
        .build();
    assert!(CheckedTx::verify_commitment(forged_tx)
        .unwrap_err()
        .reason
        .contains("Schnorr signature verification failed"));
}

#[test]
fn verify_cooperative_close_checks_two_homogeneous_outputs() {
    let ok_tx = sign_funding_tx(minimal_tx(
        vec![default_input(0)],
        vec![
            (valid_output(100_000_000_000, vec![1u8; 20]), vec![]),
            (valid_output(100_000_000_000, vec![2u8; 20]), vec![]),
        ],
        None,
    ));
    assert!(CheckedTx::verify_cooperative_close(ok_tx).is_ok());

    // Mismatched type scripts (one UDT, one plain CKB) rejected.
    let mismatched_tx = sign_funding_tx(minimal_tx(
        vec![default_input(0)],
        vec![
            (
                valid_udt_output(200_000_000_000, vec![1u8; 20]),
                100u128.to_le_bytes().to_vec(),
            ),
            (valid_output(100_000_000_000, vec![2u8; 20]), vec![]),
        ],
        None,
    ));
    assert!(CheckedTx::verify_cooperative_close(mismatched_tx).is_err());

    // Single output rejected.
    let single_output_tx = sign_funding_tx(minimal_tx(
        vec![default_input(0)],
        vec![(valid_output(100_000_000_000, vec![1u8; 20]), vec![])],
        None,
    ));
    assert!(CheckedTx::verify_cooperative_close(single_output_tx).is_err());

    // Forged Schnorr signature on cooperative close rejected (G5).
    let base_close = minimal_tx(
        vec![default_input(0)],
        vec![
            (valid_output(100_000_000_000, vec![1u8; 20]), vec![]),
            (valid_output(100_000_000_000, vec![2u8; 20]), vec![]),
        ],
        None,
    );
    let mut forged_close_wit = sign_funding_tx(base_close.clone())
        .witnesses()
        .get(0)
        .unwrap()
        .raw_data()
        .to_vec();
    forged_close_wit[60] ^= 0x01;
    let forged_close_tx = base_close
        .as_advanced_builder()
        .set_witnesses(vec![forged_close_wit.pack()])
        .build();
    assert!(CheckedTx::verify_cooperative_close(forged_close_tx)
        .unwrap_err()
        .reason
        .contains("Schnorr signature verification failed"));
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
    let full_delay_since = delay_epoch_since(3, 0, 1);

    for for_remote in [true, false] {
        let party_unlock = if for_remote { 0xFF } else { 0xFE };
        let local_refundable_htlc = build_htlc_bytes(for_remote, 100_000_000_000, 100);
        let counterparty_refundable_htlc = build_htlc_bytes(!for_remote, 100_000_000_000, 100);

        let (local_in_args, local_succ_args) = settlement_input_and_successor_args(
            &[local_refundable_htlc.clone()],
            Some(50_000_000_000),
            Some(50_000_000_000),
            &[(party_unlock, 0, true)],
            false,
        );
        let local_input_cell = valid_output(200_000_000_000, local_in_args);

        // 1. Expired locally-refundable TLC + unsettled counterparty -> MUST fail.
        let tx = minimal_tx(
            vec![default_input(full_delay_since)],
            vec![
                (valid_output(150_000_000_000, local_succ_args), vec![]),
                (valid_output(49_999_000_000, vec![0u8; 20]), vec![]),
            ],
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
                input_output: &local_input_cell,
                input_data: &[],
                has_verified_preimage: |_| false,
            },
        )
        .is_err());

        // 2. Same TLC, but counterparty already settled (terminal sweep) -> OK even with 1 output.
        let (term_in_args, _) = settlement_input_and_successor_args(
            &[local_refundable_htlc.clone()],
            (!for_remote).then_some(50_000_000_000),
            for_remote.then_some(50_000_000_000),
            &[(party_unlock, 0, true)],
            false,
        );
        let term_input_cell = valid_output(200_000_000_000, term_in_args);
        let terminal_tx = minimal_tx(
            vec![default_input(full_delay_since)],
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
                input_output: &term_input_cell,
                input_data: &[],
                has_verified_preimage: |_| false,
            },
        )
        .is_ok());

        let (cp_in_args, cp_succ_args) = settlement_input_and_successor_args(
            &[counterparty_refundable_htlc.clone()],
            Some(50_000_000_000),
            Some(50_000_000_000),
            &[(party_unlock, 0, true)],
            false,
        );
        let cp_input_cell = valid_output(200_000_000_000, cp_in_args);

        // 3. Expired counterparty-refundable TLC WITH verified preimage -> MUST fail.
        let tx_with_preimage = minimal_tx(
            vec![default_input(full_delay_since)],
            vec![
                (valid_output(150_000_000_000, cp_succ_args.clone()), vec![]),
                (valid_output(49_999_000_000, vec![0u8; 20]), vec![]),
            ],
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
                input_output: &cp_input_cell,
                input_data: &[],
                has_verified_preimage: |_| true,
            },
        )
        .is_err());

        // 4. Unexpired counterparty-refundable TLC WITHOUT preimage -> MUST fail.
        let tx_unexpired = minimal_tx(
            vec![default_input(full_delay_since)],
            vec![
                (valid_output(150_000_000_000, cp_succ_args.clone()), vec![]),
                (valid_output(49_999_000_000, vec![0u8; 20]), vec![]),
            ],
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
                input_output: &cp_input_cell,
                input_data: &[],
                has_verified_preimage: |_| false,
            },
        )
        .is_err());

        // 5. Expired counterparty-refundable TLC WITHOUT preimage -> OK.
        let tx_safe = minimal_tx(
            vec![default_input(full_delay_since)],
            vec![
                (valid_output(150_000_000_000, cp_succ_args), vec![]),
                (valid_output(49_999_000_000, vec![0u8; 20]), vec![]),
            ],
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
                input_output: &cp_input_cell,
                input_data: &[],
                has_verified_preimage: |_| false,
            },
        )
        .is_ok());
    }
}

#[test]
fn verify_settlement_enforces_p0_udt_conservation_since_mode_and_underflow() {
    let full_delay_since = delay_epoch_since(3, 0, 1);
    let one_third_delay_since = delay_epoch_since(1, 0, 1);

    // 1. Preimage unlock MUST NOT carry an absolute-timestamp input since (C-P0-4).
    let preimage_htlc = build_htlc_bytes(false, 100_000_000_000, 100);
    let (preimage_in_args, preimage_succ_args) = settlement_input_and_successor_args(
        &[preimage_htlc.clone()],
        Some(50_000_000_000),
        Some(50_000_000_000),
        &[(0, 1, true)],
        false,
    );
    let ckb_input = valid_output(200_000_000_000, preimage_in_args);
    let abs_ts_input = CellInput::new_builder()
        .previous_output(OutPoint::new(Byte32::from([1u8; 32]), 0))
        .since((0x40u64 << 56) | 200)
        .build();
    let bad_preimage_since_tx = minimal_tx(
        vec![default_input(one_third_delay_since), abs_ts_input],
        vec![
            (
                valid_output(100_000_000_000, preimage_succ_args.clone()),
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
    let (udt_in_args, udt_succ_args) =
        settlement_input_and_successor_args(&[], Some(500), Some(500), &[(0xFF, 0, true)], false);
    let udt_input = valid_udt_output(300_000_000_000, udt_in_args);
    let udt_input_data = 1_000u128.to_le_bytes();
    let udt_successor_min_cap = valid_udt_output(0, udt_succ_args.clone())
        .occupied_capacity(Capacity::bytes(16).unwrap())
        .unwrap()
        .as_u64();

    // Burn 100 UDT (outputs sum to 900 instead of 1000) -> rejected.
    let udt_burn_tx = minimal_tx(
        vec![default_input(full_delay_since)],
        vec![
            (
                valid_udt_output(udt_successor_min_cap, udt_succ_args.clone()),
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
        vec![default_input(full_delay_since)],
        vec![
            (
                valid_udt_output(udt_successor_min_cap + 10_000_000_000, udt_succ_args),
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
    let (small_in_args, small_succ_args) = settlement_input_and_successor_args(
        &[small_tlc.clone()],
        Some(50_000_000_000),
        Some(50_000_000_000),
        &[(0, 1, false)],
        false,
    );
    let small_ckb_input = valid_output(200_000_000_000, small_in_args);
    let small_tlc_tx = minimal_tx(
        vec![default_input(one_third_delay_since)],
        vec![
            (valid_output(199_000_000_000, small_succ_args), vec![]),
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
            input_output: &small_ckb_input,
            input_data: &[],
            has_verified_preimage: |_| true,
        },
    )
    .is_ok());

    // Finalized verify_settlement rejects zero signature (C-P1-5).
    let zero_sig_final = minimal_tx(
        vec![default_input(one_third_delay_since)],
        vec![
            (valid_output(100_000_000_000, preimage_succ_args), vec![]),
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

#[test]
fn verify_settlement_enforces_reserved_since_bits_hashes_delays_and_preimages() {
    let one_third = delay_epoch_since(1, 0, 1);
    let two_thirds = delay_epoch_since(2, 0, 1);
    let full_delay = delay_epoch_since(3, 0, 1);

    // B2: reserved since bit 0x4100_0000_0000_0000 must be rejected on expiry unlock.
    let timeout_htlc = build_htlc_bytes(true, 100_000_000_000, 100);
    let (timeout_in_args, timeout_succ_args) = settlement_input_and_successor_args(
        &[timeout_htlc.clone()],
        Some(50_000_000_000),
        Some(50_000_000_000),
        &[(0, 0, true)],
        false,
    );
    let timeout_input_cell = valid_output(200_000_000_000, timeout_in_args);
    let spoofed_ts_input = CellInput::new_builder()
        .previous_output(OutPoint::new(Byte32::from([2u8; 32]), 0))
        .since(0x4100_0000_0000_0000)
        .build();
    let spoofed_tx = minimal_tx(
        vec![default_input(two_thirds), spoofed_ts_input],
        vec![
            (
                valid_output(100_000_000_000, timeout_succ_args.clone()),
                vec![],
            ),
            (valid_output(99_999_000_000, vec![0u8; 20]), vec![]),
        ],
        Some(build_settlement_witness(
            &[timeout_htlc.clone()],
            Some(50_000_000_000),
            Some(50_000_000_000),
            &[(0, 0, true)],
        )),
    );
    assert!(CheckedTx::verify_settlement(
        spoofed_tx,
        SettlementTxInvariantContext {
            for_remote: true,
            current_time: 150_000,
            expected_pending_tlc_count: 1,
            input_output: &timeout_input_cell,
            input_data: &[],
            has_verified_preimage: |_| false,
        },
    )
    .unwrap_err()
    .reason
    .contains("reserved since flags"));

    // Valid expiry unlock with valid timestamp since passes.
    let valid_ts_input = CellInput::new_builder()
        .previous_output(OutPoint::new(Byte32::from([3u8; 32]), 0))
        .since((0x40u64 << 56) | 100)
        .build();
    let valid_expiry_tx = minimal_tx(
        vec![default_input(two_thirds), valid_ts_input.clone()],
        vec![
            (
                valid_output(100_000_000_000, timeout_succ_args.clone()),
                vec![],
            ),
            (valid_output(99_999_000_000, vec![0u8; 20]), vec![]),
        ],
        Some(build_settlement_witness(
            &[timeout_htlc.clone()],
            Some(50_000_000_000),
            Some(50_000_000_000),
            &[(0, 0, true)],
        )),
    );
    assert!(CheckedTx::verify_settlement(
        valid_expiry_tx,
        SettlementTxInvariantContext {
            for_remote: true,
            current_time: 150_000,
            expected_pending_tlc_count: 1,
            input_output: &timeout_input_cell,
            input_data: &[],
            has_verified_preimage: |_| false,
        },
    )
    .is_ok());

    // G3: expiry unlock on first settlement with < 2/3 delay_epoch rejected.
    let short_delay_expiry_tx = minimal_tx(
        vec![default_input(one_third), valid_ts_input],
        vec![
            (
                valid_output(100_000_000_000, timeout_succ_args.clone()),
                vec![],
            ),
            (valid_output(99_999_000_000, vec![0u8; 20]), vec![]),
        ],
        Some(build_settlement_witness(
            &[timeout_htlc.clone()],
            Some(50_000_000_000),
            Some(50_000_000_000),
            &[(0, 0, true)],
        )),
    );
    assert!(CheckedTx::verify_settlement(
        short_delay_expiry_tx,
        SettlementTxInvariantContext {
            for_remote: true,
            current_time: 150_000,
            expected_pending_tlc_count: 1,
            input_output: &timeout_input_cell,
            input_data: &[],
            has_verified_preimage: |_| false,
        },
    )
    .unwrap_err()
    .reason
    .contains("required delay"));

    // G3: derived settlement (args[56] == 0x01) with non-zero input[0].since rejected.
    let (derived_in_args, derived_succ_args) =
        settlement_input_and_successor_args(&[], Some(500), Some(500), &[(0xFF, 0, true)], true);
    let derived_input_cell = valid_output(100_000_000_000, derived_in_args);
    let bad_derived_since_tx = minimal_tx(
        vec![default_input(full_delay)],
        vec![
            (valid_output(99_999_999_500, derived_succ_args), vec![]),
            (valid_output(41_000_000_000, vec![0u8; 20]), vec![]),
        ],
        Some(build_settlement_witness(
            &[],
            Some(500),
            Some(500),
            &[(0xFF, 0, true)],
        )),
    );
    assert!(CheckedTx::verify_settlement(
        bad_derived_since_tx,
        SettlementTxInvariantContext {
            for_remote: true,
            current_time: 150_000,
            expected_pending_tlc_count: 0,
            input_output: &derived_input_cell,
            input_data: &[],
            has_verified_preimage: |_| false,
        },
    )
    .unwrap_err()
    .reason
    .contains("derived settlement tx input[0].since must be 0"));

    // G1: mismatched input witness hash in input_args[36..56] rejected.
    let mut bad_input_args = timeout_input_cell.lock().args().raw_data().to_vec();
    bad_input_args[36] ^= 0xFF;
    let bad_hash_input_cell = valid_output(200_000_000_000, bad_input_args);
    let g1_tx = minimal_tx(
        vec![default_input(two_thirds)],
        vec![
            (
                valid_output(100_000_000_000, timeout_succ_args.clone()),
                vec![],
            ),
            (valid_output(99_999_000_000, vec![0u8; 20]), vec![]),
        ],
        Some(build_settlement_witness(
            &[timeout_htlc.clone()],
            Some(50_000_000_000),
            Some(50_000_000_000),
            &[(0, 0, true)],
        )),
    );
    assert!(verify_settlement_template(
        &g1_tx,
        &SettlementTxInvariantContext {
            for_remote: true,
            current_time: 150_000,
            expected_pending_tlc_count: 1,
            input_output: &bad_hash_input_cell,
            input_data: &[],
            has_verified_preimage: |_| false,
        },
    )
    .unwrap_err()
    .reason
    .contains("state hash does not match"));

    // G2: mismatched successor output[0] lock args hash rejected.
    let mut bad_succ_args = timeout_succ_args;
    bad_succ_args[36] ^= 0xFF;
    let g2_tx = minimal_tx(
        vec![default_input(two_thirds)],
        vec![
            (valid_output(100_000_000_000, bad_succ_args), vec![]),
            (valid_output(99_999_000_000, vec![0u8; 20]), vec![]),
        ],
        Some(build_settlement_witness(
            &[timeout_htlc],
            Some(50_000_000_000),
            Some(50_000_000_000),
            &[(0, 0, true)],
        )),
    );
    assert!(verify_settlement_template(
        &g2_tx,
        &SettlementTxInvariantContext {
            for_remote: true,
            current_time: 150_000,
            expected_pending_tlc_count: 1,
            input_output: &timeout_input_cell,
            input_data: &[],
            has_verified_preimage: |_| false,
        },
    )
    .unwrap_err()
    .reason
    .contains("updated settlement script"));

    // G4: SHA-256 preimage accepted when matching, rejected when wrong.
    let sha256_preimage = [0x5A; 32];
    let sha256_htlc = build_htlc_bytes_with_algo(
        false,
        HashAlgorithm::Sha256,
        &sha256_preimage,
        100_000_000_000,
        100,
    );
    let (sha_in_args, sha_succ_args) = settlement_input_and_successor_args(
        &[sha256_htlc.clone()],
        Some(50_000_000_000),
        Some(50_000_000_000),
        &[(0, 1, true)],
        false,
    );
    let sha_input_cell = valid_output(200_000_000_000, sha_in_args);

    let ok_sha_tx = minimal_tx(
        vec![default_input(one_third)],
        vec![
            (valid_output(100_000_000_000, sha_succ_args.clone()), vec![]),
            (valid_output(99_999_000_000, vec![0u8; 20]), vec![]),
        ],
        Some(build_settlement_witness_with_preimage(
            &[sha256_htlc.clone()],
            Some(50_000_000_000),
            Some(50_000_000_000),
            &[(0, 1, true)],
            &sha256_preimage,
        )),
    );
    assert!(CheckedTx::verify_settlement(
        ok_sha_tx,
        SettlementTxInvariantContext {
            for_remote: true,
            current_time: 150_000,
            expected_pending_tlc_count: 1,
            input_output: &sha_input_cell,
            input_data: &[],
            has_verified_preimage: |_| true,
        },
    )
    .is_ok());

    let wrong_preimage = [0x5B; 32];
    let bad_sha_tx = minimal_tx(
        vec![default_input(one_third)],
        vec![
            (valid_output(100_000_000_000, sha_succ_args), vec![]),
            (valid_output(99_999_000_000, vec![0u8; 20]), vec![]),
        ],
        Some(build_settlement_witness_with_preimage(
            &[sha256_htlc],
            Some(50_000_000_000),
            Some(50_000_000_000),
            &[(0, 1, true)],
            &wrong_preimage,
        )),
    );
    assert!(CheckedTx::verify_settlement(
        bad_sha_tx,
        SettlementTxInvariantContext {
            for_remote: true,
            current_time: 150_000,
            expected_pending_tlc_count: 1,
            input_output: &sha_input_cell,
            input_data: &[],
            has_verified_preimage: |_| true,
        },
    )
    .unwrap_err()
    .reason
    .contains("preimage hash mismatch"));

    // G1: 57-byte input args and invalid V2 feature byte at input_args[57] rejected.
    let mut short_57_args = timeout_input_cell.lock().args().raw_data().to_vec();
    short_57_args.truncate(57);
    let short_57_input = valid_output(200_000_000_000, short_57_args);
    let short_57_tx = minimal_tx(
        vec![default_input(two_thirds)],
        vec![
            (
                valid_output(100_000_000_000, valid_commitment_args(true)),
                vec![],
            ),
            (valid_output(99_999_000_000, vec![0u8; 20]), vec![]),
        ],
        Some(build_settlement_witness(
            &[build_htlc_bytes(true, 100_000_000_000, 100)],
            Some(50_000_000_000),
            Some(50_000_000_000),
            &[(0, 0, true)],
        )),
    );
    assert!(verify_settlement_template(
        &short_57_tx,
        &SettlementTxInvariantContext {
            for_remote: true,
            current_time: 150_000,
            expected_pending_tlc_count: 1,
            input_output: &short_57_input,
            input_data: &[],
            has_verified_preimage: |_| false,
        },
    )
    .unwrap_err()
    .reason
    .contains("invalid for V2 commitment"));

    let mut bad_feat_args = timeout_input_cell.lock().args().raw_data().to_vec();
    bad_feat_args[57] = 0xFF;
    let bad_feat_input = valid_output(200_000_000_000, bad_feat_args);
    assert!(verify_settlement_template(
        &short_57_tx,
        &SettlementTxInvariantContext {
            for_remote: true,
            current_time: 150_000,
            expected_pending_tlc_count: 1,
            input_output: &bad_feat_input,
            input_data: &[],
            has_verified_preimage: |_| false,
        },
    )
    .unwrap_err()
    .reason
    .contains("invalid for V2 commitment"));

    // B2: actual_secs < required_secs (99 < 100) rejected, and two absolute-timestamp inputs
    // [99, 200] rejected (first absolute-timestamp input governs).
    let timeout_htlc2 = build_htlc_bytes(true, 100_000_000_000, 100);
    let (t2_in_args, t2_succ_args) = settlement_input_and_successor_args(
        &[timeout_htlc2.clone()],
        Some(50_000_000_000),
        Some(50_000_000_000),
        &[(0, 0, true)],
        false,
    );
    let t2_input_cell = valid_output(200_000_000_000, t2_in_args);
    let ts_99_input = CellInput::new_builder()
        .previous_output(OutPoint::new(Byte32::from([4u8; 32]), 0))
        .since((0x40u64 << 56) | 99)
        .build();
    let ts_200_input = CellInput::new_builder()
        .previous_output(OutPoint::new(Byte32::from([5u8; 32]), 0))
        .since((0x40u64 << 56) | 200)
        .build();
    let low_ts_tx = minimal_tx(
        vec![default_input(two_thirds), ts_99_input.clone()],
        vec![
            (valid_output(100_000_000_000, t2_succ_args.clone()), vec![]),
            (valid_output(99_999_000_000, vec![0u8; 20]), vec![]),
        ],
        Some(build_settlement_witness(
            &[timeout_htlc2.clone()],
            Some(50_000_000_000),
            Some(50_000_000_000),
            &[(0, 0, true)],
        )),
    );
    assert!(CheckedTx::verify_settlement(
        low_ts_tx,
        SettlementTxInvariantContext {
            for_remote: true,
            current_time: 150_000,
            expected_pending_tlc_count: 1,
            input_output: &t2_input_cell,
            input_data: &[],
            has_verified_preimage: |_| false,
        },
    )
    .unwrap_err()
    .reason
    .contains("required HTLC expiry"));

    let two_ts_tx = minimal_tx(
        vec![default_input(two_thirds), ts_99_input, ts_200_input],
        vec![
            (valid_output(100_000_000_000, t2_succ_args), vec![]),
            (valid_output(99_999_000_000, vec![0u8; 20]), vec![]),
        ],
        Some(build_settlement_witness(
            &[timeout_htlc2],
            Some(50_000_000_000),
            Some(50_000_000_000),
            &[(0, 0, true)],
        )),
    );
    assert!(CheckedTx::verify_settlement(
        two_ts_tx,
        SettlementTxInvariantContext {
            for_remote: true,
            current_time: 150_000,
            expected_pending_tlc_count: 1,
            input_output: &t2_input_cell,
            input_data: &[],
            has_verified_preimage: |_| false,
        },
    )
    .unwrap_err()
    .reason
    .contains("required HTLC expiry"));

    // B2: reserved bit set on htlc_expiry (0x4100_0000_0000_0000) rejected.
    let mut bad_expiry_htlc = build_htlc_bytes(true, 100_000_000_000, 100);
    let htlc_len = bad_expiry_htlc.len();
    bad_expiry_htlc[htlc_len - 8..htlc_len]
        .copy_from_slice(&0x4100_0000_0000_0000u64.to_le_bytes());
    let (be_in_args, be_succ_args) = settlement_input_and_successor_args(
        &[bad_expiry_htlc.clone()],
        Some(50_000_000_000),
        Some(50_000_000_000),
        &[(0, 0, true)],
        false,
    );
    let be_input_cell = valid_output(200_000_000_000, be_in_args);
    let bad_expiry_tx = minimal_tx(
        vec![default_input(two_thirds)],
        vec![
            (valid_output(100_000_000_000, be_succ_args), vec![]),
            (valid_output(99_999_000_000, vec![0u8; 20]), vec![]),
        ],
        Some(build_settlement_witness(
            &[bad_expiry_htlc],
            Some(50_000_000_000),
            Some(50_000_000_000),
            &[(0, 0, true)],
        )),
    );
    assert!(verify_settlement_template(
        &bad_expiry_tx,
        &SettlementTxInvariantContext {
            for_remote: true,
            current_time: 150_000,
            expected_pending_tlc_count: 1,
            input_output: &be_input_cell,
            input_data: &[],
            has_verified_preimage: |_| false,
        },
    )
    .unwrap_err()
    .reason
    .contains("non-timestamp or invalid expiry"));

    // G3: 1x party delay (2/3 rejected) and 1/3 preimage delay (too small rejected).
    let (party_in_args, party_succ_args) = settlement_input_and_successor_args(
        &[],
        Some(50_000_000_000),
        Some(50_000_000_000),
        &[(0xFF, 0, true)],
        false,
    );
    let party_input_cell = valid_output(100_000_000_000, party_in_args);
    let short_party_delay_tx = minimal_tx(
        vec![default_input(two_thirds)],
        vec![
            (valid_output(50_000_000_000, party_succ_args), vec![]),
            (valid_output(49_999_000_000, vec![0u8; 20]), vec![]),
        ],
        Some(build_settlement_witness(
            &[],
            Some(50_000_000_000),
            Some(50_000_000_000),
            &[(0xFF, 0, true)],
        )),
    );
    assert!(CheckedTx::verify_settlement(
        short_party_delay_tx,
        SettlementTxInvariantContext {
            for_remote: true,
            current_time: 150_000,
            expected_pending_tlc_count: 0,
            input_output: &party_input_cell,
            input_data: &[],
            has_verified_preimage: |_| false,
        },
    )
    .unwrap_err()
    .reason
    .contains("required delay"));

    let preimage_htlc_g3 = build_htlc_bytes(false, 100_000_000_000, 100);
    let (p3_in_args, p3_succ_args) = settlement_input_and_successor_args(
        &[preimage_htlc_g3.clone()],
        Some(50_000_000_000),
        Some(50_000_000_000),
        &[(0, 1, true)],
        false,
    );
    let p3_input_cell = valid_output(200_000_000_000, p3_in_args);
    let too_small_preimage_delay = delay_epoch_since(0, 1, 2); // 0.5 < 1.0 (1/3 of 3)
    let short_preimage_delay_tx = minimal_tx(
        vec![default_input(too_small_preimage_delay)],
        vec![
            (valid_output(100_000_000_000, p3_succ_args), vec![]),
            (valid_output(99_999_000_000, vec![0u8; 20]), vec![]),
        ],
        Some(build_settlement_witness(
            &[preimage_htlc_g3],
            Some(50_000_000_000),
            Some(50_000_000_000),
            &[(0, 1, true)],
        )),
    );
    assert!(CheckedTx::verify_settlement(
        short_preimage_delay_tx,
        SettlementTxInvariantContext {
            for_remote: true,
            current_time: 150_000,
            expected_pending_tlc_count: 1,
            input_output: &p3_input_cell,
            input_data: &[],
            has_verified_preimage: |_| true,
        },
    )
    .unwrap_err()
    .reason
    .contains("required delay"));
}
