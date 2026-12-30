use std::collections::HashSet;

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
    TxInvariantViolation, FUNDING_LOCK_WITNESS_LEN, REVOCATION_WITNESS_LEN,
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

fn commitment_args(derived: bool, witness_hash: Option<&[u8; 32]>) -> Vec<u8> {
    let mut args = vec![0u8; 58];
    args[20..28].copy_from_slice(&delay_epoch_since(3, 0, 1).to_le_bytes());
    if let Some(hash) = witness_hash {
        args[36..56].copy_from_slice(&hash[0..20]);
    }
    args[56] = u8::from(derived);
    args[57] = ChannelFeatures::V2.bits();
    args
}

fn udt_type_script() -> Script {
    Script::new_builder()
        .code_hash(Byte32::from([0x77; 32]))
        .args([0x55u8; 32])
        .build()
}

fn output(capacity: u64, lock_args: Vec<u8>) -> CellOutput {
    CellOutput::new_builder()
        .capacity(capacity)
        .lock(Script::new_builder().args(lock_args.pack()).build())
        .build()
}

fn udt_output(capacity: u64, lock_args: Vec<u8>) -> CellOutput {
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
    let mut builder = TransactionView::new_advanced_builder().cell_dep(CellDep::default());
    for input in inputs {
        builder = builder.input(input);
    }
    for (out, data) in outputs {
        builder = builder.output(out).output_data(data.pack());
    }
    if let Some(w) = witness {
        builder = builder.witness(w.pack());
    }
    builder.build()
}

fn input_with(seed: u8, since: u64) -> CellInput {
    let outpoint = if seed == 0 {
        OutPoint::default()
    } else {
        OutPoint::new(Byte32::from([seed; 32]), 0)
    };
    CellInput::new_builder()
        .previous_output(outpoint)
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

fn htlc_bytes(
    is_offered: bool,
    hash_algo: HashAlgorithm,
    preimage: &[u8; 32],
    amount: u128,
    expiry_secs: u64,
) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(65 + ChannelFeatures::PAYMENT_HASH_LEN);
    let mut htlc_type = u8::from(!is_offered);
    if matches!(hash_algo, HashAlgorithm::Sha256) {
        htlc_type |= 0b0000_0010;
    }
    bytes.push(htlc_type);
    bytes.extend_from_slice(&amount.to_le_bytes());
    let digest = hash_algo.hash(preimage);
    bytes.extend_from_slice(&digest[..ChannelFeatures::PAYMENT_HASH_LEN]);
    bytes.extend_from_slice(&[0x11; 20]);
    bytes.extend_from_slice(&[0x22; 20]);
    bytes.extend_from_slice(&((0x40u64 << 56) | expiry_secs).to_le_bytes());
    bytes
}

fn ckb_htlc(is_offered: bool, amount: u128, expiry_secs: u64) -> Vec<u8> {
    htlc_bytes(
        is_offered,
        HashAlgorithm::CkbHash,
        &TEST_PREIMAGE,
        amount,
        expiry_secs,
    )
}

fn settlement_state(
    htlcs: &[Vec<u8>],
    remote_amount: Option<u128>,
    local_amount: Option<u128>,
) -> Vec<u8> {
    let mut state = vec![htlcs.len() as u8];
    for htlc in htlcs {
        state.extend_from_slice(htlc);
    }
    for (tag, amount) in [(0xAAu8, remote_amount), (0xBBu8, local_amount)] {
        match amount {
            None => state.extend_from_slice(&[0u8; 36]),
            Some(amt) => {
                state.extend_from_slice(&[tag; 20]);
                state.extend_from_slice(&amt.to_le_bytes());
            }
        }
    }
    state
}

/// Compact fixture builder for settlement invariant tests.
struct SettlementCase {
    for_remote: bool,
    current_time: u64,
    derived_input: bool,
    has_preimage: bool,
    htlcs: Vec<Vec<u8>>,
    remote_amount: Option<u128>,
    local_amount: Option<u128>,
    unlocks: Vec<(u8, u8, bool)>,
    preimage: [u8; 32],
    input_cap: u64,
    udt_input_amount: Option<u128>,
    input0_since: u64,
    extra_inputs: Vec<CellInput>,
}

impl SettlementCase {
    fn ckb(
        for_remote: bool,
        htlcs: Vec<Vec<u8>>,
        remote_amount: Option<u128>,
        local_amount: Option<u128>,
        unlocks: Vec<(u8, u8, bool)>,
        input0_since: u64,
    ) -> Self {
        Self {
            for_remote,
            current_time: 150_000,
            derived_input: false,
            has_preimage: false,
            htlcs,
            remote_amount,
            local_amount,
            unlocks,
            preimage: TEST_PREIMAGE,
            input_cap: 200_000_000_000,
            udt_input_amount: None,
            input0_since,
            extra_inputs: vec![],
        }
    }

    fn args_pair(&self) -> (Vec<u8>, Vec<u8>) {
        let cur = settlement_state(&self.htlcs, self.remote_amount, self.local_amount);
        let in_args = commitment_args(self.derived_input, Some(&blake2b_256(&cur)));
        let unlocked: HashSet<usize> = self
            .unlocks
            .iter()
            .filter(|&&(t, _, _)| t < 0xFE)
            .map(|&(t, _, _)| usize::from(t))
            .collect();
        let remaining: Vec<Vec<u8>> = self
            .htlcs
            .iter()
            .enumerate()
            .filter(|&(i, _)| !unlocked.contains(&i))
            .map(|(_, h)| h.clone())
            .collect();
        let next_remote = (!self.unlocks.iter().any(|&(t, _, _)| t == 0xFE))
            .then_some(self.remote_amount)
            .flatten();
        let next_local = (!self.unlocks.iter().any(|&(t, _, _)| t == 0xFF))
            .then_some(self.local_amount)
            .flatten();
        let next = settlement_state(&remaining, next_remote, next_local);
        let succ_args = commitment_args(true, Some(&blake2b_256(&next)));
        (in_args, succ_args)
    }

    fn witness(&self) -> Vec<u8> {
        let mut w = Vec::new();
        w.extend_from_slice(&XUDT_COMPATIBLE_WITNESS);
        w.push(0x01);
        w.extend_from_slice(&settlement_state(
            &self.htlcs,
            self.remote_amount,
            self.local_amount,
        ));
        for &(unlock_type, with_preimage, non_zero_sig) in &self.unlocks {
            w.push(unlock_type);
            w.push(with_preimage);
            w.extend_from_slice(&[if non_zero_sig { 0x42 } else { 0x00 }; 65]);
            if with_preimage == 1 {
                w.extend_from_slice(&self.preimage);
            }
        }
        w
    }

    fn build_with_outputs(
        &self,
        input_args_override: Option<Vec<u8>>,
        outputs: Vec<(CellOutput, Vec<u8>)>,
    ) -> (CellOutput, Vec<u8>, TransactionView) {
        let (in_args, _) = self.args_pair();
        let in_args = input_args_override.unwrap_or(in_args);
        let (input_cell, input_data) = match self.udt_input_amount {
            Some(amt) => (
                udt_output(self.input_cap, in_args),
                amt.to_le_bytes().to_vec(),
            ),
            None => (output(self.input_cap, in_args), vec![]),
        };
        let mut inputs = vec![input_with(0, self.input0_since)];
        inputs.extend(self.extra_inputs.clone());
        let tx = minimal_tx(inputs, outputs, Some(self.witness()));
        (input_cell, input_data, tx)
    }

    fn verify_with(
        &self,
        input_cell: &CellOutput,
        input_data: &[u8],
        tx: TransactionView,
        finalized: bool,
    ) -> Result<(), TxInvariantViolation> {
        let ctx = SettlementTxInvariantContext {
            for_remote: self.for_remote,
            current_time: self.current_time,
            expected_pending_tlc_count: self.htlcs.len(),
            input_output: input_cell,
            input_data,
            has_verified_preimage: |_| self.has_preimage,
        };
        if finalized {
            CheckedTx::verify_settlement(tx, ctx).map(|_| ())
        } else {
            verify_settlement_template(&tx, &ctx)
        }
    }
}

#[test]
fn verify_common_rejects_empty_dust_duplicate_inputs_and_cell_deps() {
    let empty_tx = TransactionView::new_advanced_builder().build();
    assert!(CheckedTx::verify_funding(empty_tx.clone()).is_err());
    assert!(CheckedTx::verify_commitment(empty_tx).is_err());

    let dust_tx = minimal_tx(
        vec![input_with(0, 0)],
        vec![(output(1_000, vec![0u8; 20]), vec![])],
        None,
    );
    let err = CheckedTx::verify_funding(dust_tx).unwrap_err();
    assert_eq!(err.kind, CheckedTxKind::Funding);
    assert!(err.reason.contains("occupied capacity"));
    assert!(!err.is_transient());

    let dup_input_tx = minimal_tx(
        vec![input_with(0, 0), input_with(0, 0)],
        vec![(output(200_000_000_000, vec![0u8; 20]), vec![])],
        None,
    );
    assert!(CheckedTx::verify_funding(dup_input_tx)
        .unwrap_err()
        .reason
        .contains("duplicate input"));

    let dup_dep_tx = TransactionView::new_advanced_builder()
        .cell_dep(CellDep::default())
        .cell_dep(CellDep::default())
        .input(input_with(0, 0))
        .output(output(200_000_000_000, vec![0u8; 20]))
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
        vec![input_with(0, 0)],
        vec![(output(200_000_000_000, vec![0u8; 20]), vec![])],
        None,
    );
    assert!(CheckedTx::verify_funding(ok_tx).is_ok());

    let short_args = minimal_tx(
        vec![input_with(0, 0)],
        vec![(output(200_000_000_000, vec![0u8; 19]), vec![])],
        None,
    );
    assert!(CheckedTx::verify_funding(short_args).is_err());

    let short_udt_data = minimal_tx(
        vec![input_with(0, 0)],
        vec![(udt_output(200_000_000_000, vec![0u8; 20]), vec![1; 8])],
        None,
    );
    assert!(CheckedTx::verify_funding(short_udt_data).is_err());
}

#[test]
fn verify_commitment_checks_args_delay_epoch_since_and_single_output() {
    let base_commit = |args: Vec<u8>, since: u64| {
        sign_funding_tx(minimal_tx(
            vec![input_with(0, since)],
            vec![(output(200_000_000_000, args), vec![])],
            None,
        ))
    };

    let checked = CheckedTx::verify_commitment(base_commit(commitment_args(false, None), 0))
        .expect("valid commitment");
    assert_eq!(checked.kind(), CheckedTxKind::Commitment);

    // Appending a CellDep after signing must still pass (compute_tx_message empties cell_deps).
    let extra_dep = CellDep::new_builder()
        .out_point(OutPoint::new(Byte32::from([0xCC; 32]), 0))
        .build();
    let with_dep = base_commit(commitment_args(false, None), 0)
        .as_advanced_builder()
        .cell_dep(extra_dep)
        .build();
    assert!(CheckedTx::verify_commitment(with_dep).is_ok());

    // Derived 0x01 flag, non-zero since, and extra output rejected.
    assert!(CheckedTx::verify_commitment(base_commit(commitment_args(true, None), 0)).is_err());
    assert!(CheckedTx::verify_commitment(base_commit(commitment_args(false, None), 1)).is_err());
    let two_out = sign_funding_tx(minimal_tx(
        vec![input_with(0, 0)],
        vec![
            (
                output(200_000_000_000, commitment_args(false, None)),
                vec![],
            ),
            (output(100_000_000_000, vec![0u8; 20]), vec![]),
        ],
        None,
    ));
    assert!(CheckedTx::verify_commitment(two_out).is_err());

    // Table-driven invalid delay_epoch cases (B1/B2).
    let bad_frac = Since::new(
        SinceType::EpochNumberWithFraction,
        EpochNumberWithFraction::new_unchecked(3, 1, 1).full_value(),
        true,
    )
    .value();
    for (raw_delay, expected_err) in [
        (0u64, "must be relative"),
        (0xa000_0000_0000_0001u64, "invalid fraction"),
        (0xa100_0001_0000_0001u64, "reserved since flags"),
        (0x2000_0001_0000_0003u64, "must be relative"),
        (bad_frac, "invalid fraction"),
    ] {
        let mut args = commitment_args(false, None);
        args[20..28].copy_from_slice(&raw_delay.to_le_bytes());
        assert!(
            CheckedTx::verify_commitment(base_commit(args, 0))
                .unwrap_err()
                .reason
                .contains(expected_err),
            "delay 0x{raw_delay:016x} expected error containing {expected_err:?}"
        );
    }

    // Zeroed pubkey and forged Schnorr signature rejected (G5).
    let unsigned = minimal_tx(
        vec![input_with(0, 0)],
        vec![(
            output(200_000_000_000, commitment_args(false, None)),
            vec![],
        )],
        None,
    );
    let mut zero_pk = [0x11; FUNDING_LOCK_WITNESS_LEN];
    zero_pk[..16].copy_from_slice(&XUDT_COMPATIBLE_WITNESS);
    zero_pk[16..48].fill(0);
    assert!(CheckedTx::verify_commitment(
        unsigned
            .as_advanced_builder()
            .set_witnesses(vec![zero_pk.pack()])
            .build()
    )
    .unwrap_err()
    .reason
    .contains("zeroed pubkey or signature"));

    let mut forged = sign_funding_tx(unsigned.clone())
        .witnesses()
        .get(0)
        .unwrap()
        .raw_data()
        .to_vec();
    forged[60] ^= 0x01;
    assert!(CheckedTx::verify_commitment(
        unsigned
            .as_advanced_builder()
            .set_witnesses(vec![forged.pack()])
            .build()
    )
    .unwrap_err()
    .reason
    .contains("Schnorr signature verification failed"));
}

#[test]
fn verify_cooperative_close_checks_two_homogeneous_outputs() {
    let base_close = minimal_tx(
        vec![input_with(0, 0)],
        vec![
            (output(100_000_000_000, vec![1u8; 20]), vec![]),
            (output(100_000_000_000, vec![2u8; 20]), vec![]),
        ],
        None,
    );
    assert!(CheckedTx::verify_cooperative_close(sign_funding_tx(base_close.clone())).is_ok());

    let mismatched = sign_funding_tx(minimal_tx(
        vec![input_with(0, 0)],
        vec![
            (
                udt_output(200_000_000_000, vec![1u8; 20]),
                100u128.to_le_bytes().to_vec(),
            ),
            (output(100_000_000_000, vec![2u8; 20]), vec![]),
        ],
        None,
    ));
    assert!(CheckedTx::verify_cooperative_close(mismatched).is_err());

    let single_out = sign_funding_tx(minimal_tx(
        vec![input_with(0, 0)],
        vec![(output(100_000_000_000, vec![1u8; 20]), vec![])],
        None,
    ));
    assert!(CheckedTx::verify_cooperative_close(single_out).is_err());

    let mut forged = sign_funding_tx(base_close.clone())
        .witnesses()
        .get(0)
        .unwrap()
        .raw_data()
        .to_vec();
    forged[60] ^= 0x01;
    assert!(CheckedTx::verify_cooperative_close(
        base_close
            .as_advanced_builder()
            .set_witnesses(vec![forged.pack()])
            .build()
    )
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
        vec![input_with(0, 0)],
        vec![(output(200_000_000_000, vec![0u8; 20]), vec![])],
        Some(good_witness.clone()),
    );
    assert_eq!(
        CheckedTx::verify_revocation(ok_tx)
            .expect("valid revocation")
            .kind(),
        CheckedTxKind::Revocation
    );

    let timelocked = minimal_tx(
        vec![input_with(0, 10)],
        vec![(output(200_000_000_000, vec![0u8; 20]), vec![])],
        Some(good_witness),
    );
    assert!(CheckedTx::verify_revocation(timelocked).is_err());

    let mut zero_sig = vec![0x33u8; REVOCATION_WITNESS_LEN];
    zero_sig[..16].copy_from_slice(&XUDT_COMPATIBLE_WITNESS);
    zero_sig[16] = 0x00;
    zero_sig[REVOCATION_WITNESS_LEN - 64..].fill(0);
    let zero_sig_tx = minimal_tx(
        vec![input_with(0, 0)],
        vec![(output(200_000_000_000, vec![0u8; 20]), vec![])],
        Some(zero_sig),
    );
    assert!(CheckedTx::verify_revocation(zero_sig_tx).is_err());
}

#[test]
fn verify_settlement_enforces_two_parties_all_settled_safety() {
    let full = delay_epoch_since(3, 0, 1);
    for for_remote in [true, false] {
        let party = if for_remote { 0xFF } else { 0xFE };
        let local_ref = ckb_htlc(for_remote, 100_000_000_000, 100);
        let cp_ref = ckb_htlc(!for_remote, 100_000_000_000, 100);

        // 1. Expired locally-refundable TLC + unsettled counterparty -> permanent Err.
        let c1 = SettlementCase::ckb(
            for_remote,
            vec![local_ref.clone()],
            Some(50_000_000_000),
            Some(50_000_000_000),
            vec![(party, 0, true)],
            full,
        );
        let (_, succ) = c1.args_pair();
        let (in_cell, in_data, tx) = c1.build_with_outputs(
            None,
            vec![
                (output(150_000_000_000, succ), vec![]),
                (output(49_999_000_000, vec![0u8; 20]), vec![]),
            ],
        );
        let err = c1.verify_with(&in_cell, &in_data, tx, true).unwrap_err();
        assert!(!err.is_transient());

        // 2. Counterparty already settled (terminal sweep) -> OK with 1 output.
        let c2 = SettlementCase::ckb(
            for_remote,
            vec![local_ref],
            (!for_remote).then_some(50_000_000_000),
            for_remote.then_some(50_000_000_000),
            vec![(party, 0, true)],
            full,
        );
        let (in_cell, in_data, tx) =
            c2.build_with_outputs(None, vec![(output(199_999_000_000, vec![0u8; 20]), vec![])]);
        assert!(c2.verify_with(&in_cell, &in_data, tx, true).is_ok());

        // 3..6. Counterparty-refundable TLC with preimage (permanent Err even if unexpired),
        // unexpired without preimage (transient Err), or expired without preimage (OK).
        for (current_time, has_preimage, expect_ok, expect_transient) in [
            (150_000, true, false, false),
            (50_000, true, false, false),
            (50_000, false, false, true),
            (150_000, false, true, false),
        ] {
            let mut c = SettlementCase::ckb(
                for_remote,
                vec![cp_ref.clone()],
                Some(50_000_000_000),
                Some(50_000_000_000),
                vec![(party, 0, true)],
                full,
            );
            c.current_time = current_time;
            c.has_preimage = has_preimage;
            let (_, succ) = c.args_pair();
            let (in_cell, in_data, tx) = c.build_with_outputs(
                None,
                vec![
                    (output(150_000_000_000, succ), vec![]),
                    (output(49_999_000_000, vec![0u8; 20]), vec![]),
                ],
            );
            let res = c.verify_with(&in_cell, &in_data, tx, true);
            assert_eq!(res.is_ok(), expect_ok);
            if let Err(err) = res {
                assert_eq!(err.is_transient(), expect_transient);
            }
        }
    }
}

#[test]
fn verify_settlement_enforces_p0_udt_conservation_since_mode_and_underflow() {
    let full = delay_epoch_since(3, 0, 1);
    let one_third = delay_epoch_since(1, 0, 1);

    // 1. Preimage unlock MUST NOT carry an absolute-timestamp input since (C-P0-4).
    let mut c_pre = SettlementCase::ckb(
        true,
        vec![ckb_htlc(false, 100_000_000_000, 100)],
        Some(50_000_000_000),
        Some(50_000_000_000),
        vec![(0, 1, true)],
        one_third,
    );
    c_pre.has_preimage = true;
    c_pre.extra_inputs = vec![input_with(1, (0x40u64 << 56) | 200)];
    let (_, pre_succ) = c_pre.args_pair();
    let (in_cell, in_data, tx) = c_pre.build_with_outputs(
        None,
        vec![
            (output(100_000_000_000, pre_succ.clone()), vec![]),
            (output(99_999_000_000, vec![0u8; 20]), vec![]),
        ],
    );
    assert!(c_pre
        .verify_with(&in_cell, &in_data, tx, true)
        .unwrap_err()
        .reason
        .contains("absolute-timestamp"));

    // 2. UDT settlement: silent burn, excess CKB on party settlement, and new_amount == 0 successor check.
    let mut c_udt = SettlementCase::ckb(
        true,
        vec![],
        Some(500),
        Some(500),
        vec![(0xFF, 0, true)],
        full,
    );
    c_udt.input_cap = 300_000_000_000;
    c_udt.udt_input_amount = Some(1_000);
    let (_, udt_succ) = c_udt.args_pair();
    let udt_min_cap = udt_output(0, udt_succ.clone())
        .occupied_capacity(Capacity::bytes(16).unwrap())
        .unwrap()
        .as_u64();

    // Burn 100 UDT -> rejected.
    let (in_cell, in_data, tx) = c_udt.build_with_outputs(
        None,
        vec![
            (
                udt_output(udt_min_cap, udt_succ.clone()),
                500u128.to_le_bytes().to_vec(),
            ),
            (
                udt_output(200_000_000_000, vec![0u8; 20]),
                400u128.to_le_bytes().to_vec(),
            ),
        ],
    );
    assert!(c_udt
        .verify_with(&in_cell, &in_data, tx, true)
        .unwrap_err()
        .reason
        .contains("UDT settlement outputs sum"));

    // Excess CKB in successor on party settlement -> rejected.
    let (in_cell, in_data, tx) = c_udt.build_with_outputs(
        None,
        vec![
            (
                udt_output(udt_min_cap + 10_000_000_000, udt_succ),
                500u128.to_le_bytes().to_vec(),
            ),
            (
                udt_output(200_000_000_000, vec![0u8; 20]),
                500u128.to_le_bytes().to_vec(),
            ),
        ],
    );
    assert!(c_udt
        .verify_with(&in_cell, &in_data, tx, true)
        .unwrap_err()
        .reason
        .contains("min occupied capacity"));

    // UDT new_amount == 0 with unsettled counterparty (remote_amount == Some(0), local == Some(1_000)):
    // must STILL require valid 0-UDT successor output[0]!
    let mut c_udt_zero = SettlementCase::ckb(
        true,
        vec![],
        Some(0),
        Some(1_000),
        vec![(0xFF, 0, true)],
        full,
    );
    c_udt_zero.input_cap = 300_000_000_000;
    c_udt_zero.udt_input_amount = Some(1_000);
    let (_, zero_succ) = c_udt_zero.args_pair();
    let zero_min_cap = udt_output(0, zero_succ.clone())
        .occupied_capacity(Capacity::bytes(16).unwrap())
        .unwrap()
        .as_u64();

    // Missing successor (1 output) -> rejected.
    let (in_cell, in_data, tx_missing) = c_udt_zero.build_with_outputs(
        None,
        vec![(
            udt_output(200_000_000_000, vec![0u8; 20]),
            1_000u128.to_le_bytes().to_vec(),
        )],
    );
    assert!(c_udt_zero
        .verify_with(&in_cell, &in_data, tx_missing, true)
        .unwrap_err()
        .reason
        .contains("successor commitment cell"));

    // Corrupted successor lock args -> rejected.
    let mut bad_zero_succ = zero_succ.clone();
    bad_zero_succ[36] ^= 0xFF;
    let (in_cell, in_data, tx_corrupt) = c_udt_zero.build_with_outputs(
        None,
        vec![
            (
                udt_output(zero_min_cap, bad_zero_succ),
                0u128.to_le_bytes().to_vec(),
            ),
            (
                udt_output(200_000_000_000, vec![0u8; 20]),
                1_000u128.to_le_bytes().to_vec(),
            ),
        ],
    );
    assert!(c_udt_zero
        .verify_with(&in_cell, &in_data, tx_corrupt, true)
        .unwrap_err()
        .reason
        .contains("updated settlement script"));

    // Valid 0-UDT successor output[0] -> accepted.
    let (in_cell, in_data, tx_ok_zero) = c_udt_zero.build_with_outputs(
        None,
        vec![
            (
                udt_output(zero_min_cap, zero_succ),
                0u128.to_le_bytes().to_vec(),
            ),
            (
                udt_output(200_000_000_000, vec![0u8; 20]),
                1_000u128.to_le_bytes().to_vec(),
            ),
        ],
    );
    assert!(c_udt_zero
        .verify_with(&in_cell, &in_data, tx_ok_zero, true)
        .is_ok());

    // 3. Unsigned small-TLC template passes template check; finalized rejects zero sig.
    let mut c_small = SettlementCase::ckb(
        true,
        vec![ckb_htlc(false, 1_000_000_000, 100)],
        Some(50_000_000_000),
        Some(50_000_000_000),
        vec![(0, 1, false)],
        one_third,
    );
    c_small.has_preimage = true;
    let (_, small_succ) = c_small.args_pair();
    let (in_cell, in_data, tx) = c_small.build_with_outputs(
        None,
        vec![
            (output(199_000_000_000, small_succ), vec![]),
            (output(1_000_000_000, vec![]), vec![]),
        ],
    );
    assert!(c_small.verify_with(&in_cell, &in_data, tx, false).is_ok());

    c_pre.extra_inputs.clear();
    c_pre.unlocks = vec![(0, 1, false)];
    let (in_cell, in_data, tx) = c_pre.build_with_outputs(
        None,
        vec![
            (output(100_000_000_000, pre_succ), vec![]),
            (output(99_999_000_000, vec![0u8; 20]), vec![]),
        ],
    );
    assert!(c_pre
        .verify_with(&in_cell, &in_data, tx, true)
        .unwrap_err()
        .reason
        .contains("zero signature"));
}

#[test]
fn verify_settlement_enforces_reserved_since_bits_hashes_delays_and_preimages() {
    let one_third = delay_epoch_since(1, 0, 1);
    let two_thirds = delay_epoch_since(2, 0, 1);
    let full = delay_epoch_since(3, 0, 1);

    let mut c_exp = SettlementCase::ckb(
        true,
        vec![ckb_htlc(true, 100_000_000_000, 100)],
        Some(50_000_000_000),
        Some(50_000_000_000),
        vec![(0, 0, true)],
        two_thirds,
    );
    let (exp_in_args, exp_succ) = c_exp.args_pair();
    let exp_outputs = || {
        vec![
            (output(100_000_000_000, exp_succ.clone()), vec![]),
            (output(99_999_000_000, vec![0u8; 20]), vec![]),
        ]
    };

    // B2: spoofed reserved bit, actual_secs < required_secs (99 < 100), and [99, 200] rejected; 100 passes.
    for (extra, expected_err) in [
        (
            vec![input_with(2, 0x4100_0000_0000_0000)],
            Some("reserved since flags"),
        ),
        (
            vec![input_with(4, (0x40u64 << 56) | 99)],
            Some("required HTLC expiry"),
        ),
        (
            vec![
                input_with(4, (0x40u64 << 56) | 99),
                input_with(5, (0x40u64 << 56) | 200),
            ],
            Some("required HTLC expiry"),
        ),
        (vec![input_with(3, (0x40u64 << 56) | 100)], None),
    ] {
        c_exp.extra_inputs = extra;
        let (in_cell, in_data, tx) = c_exp.build_with_outputs(None, exp_outputs());
        let res = c_exp.verify_with(&in_cell, &in_data, tx, true);
        match expected_err {
            Some(msg) => assert!(res.unwrap_err().reason.contains(msg)),
            None => assert!(res.is_ok()),
        }
    }

    // Transient immaturity when current_time <= expiry_ms on timeout HTLC unlock.
    c_exp.current_time = 90_000;
    let (in_cell, in_data, tx) = c_exp.build_with_outputs(None, exp_outputs());
    let err = c_exp.verify_with(&in_cell, &in_data, tx, true).unwrap_err();
    assert!(err.is_transient());
    c_exp.current_time = 150_000;

    // G3: expiry < 2/3 delay rejected.
    c_exp.input0_since = one_third;
    let (in_cell, in_data, tx) = c_exp.build_with_outputs(None, exp_outputs());
    assert!(c_exp
        .verify_with(&in_cell, &in_data, tx, true)
        .unwrap_err()
        .reason
        .contains("required delay"));
    c_exp.input0_since = two_thirds;
    c_exp.extra_inputs.clear();

    // G1: mismatched state hash, 57-byte args, and invalid feature byte rejected.
    for (mutate, expected_err) in [
        (
            Box::new(|a: &mut Vec<u8>| a[36] ^= 0xFF) as Box<dyn Fn(&mut Vec<u8>)>,
            "state hash does not match",
        ),
        (
            Box::new(|a: &mut Vec<u8>| a.truncate(57)),
            "invalid for V2 commitment",
        ),
        (
            Box::new(|a: &mut Vec<u8>| a[57] = 0xFF),
            "invalid for V2 commitment",
        ),
    ] {
        let mut bad_args = exp_in_args.clone();
        mutate(&mut bad_args);
        let (in_cell, in_data, tx) = c_exp.build_with_outputs(Some(bad_args), exp_outputs());
        assert!(c_exp
            .verify_with(&in_cell, &in_data, tx, false)
            .unwrap_err()
            .reason
            .contains(expected_err));
    }

    // G2: mismatched successor lock args hash rejected.
    let mut bad_succ = exp_succ;
    bad_succ[36] ^= 0xFF;
    let (in_cell, in_data, tx) = c_exp.build_with_outputs(
        None,
        vec![
            (output(100_000_000_000, bad_succ), vec![]),
            (output(99_999_000_000, vec![0u8; 20]), vec![]),
        ],
    );
    assert!(c_exp
        .verify_with(&in_cell, &in_data, tx, false)
        .unwrap_err()
        .reason
        .contains("updated settlement script"));

    // B2: reserved bit set on htlc_expiry rejected.
    let mut bad_exp_htlc = ckb_htlc(true, 100_000_000_000, 100);
    let len = bad_exp_htlc.len();
    bad_exp_htlc[len - 8..len].copy_from_slice(&0x4100_0000_0000_0000u64.to_le_bytes());
    let c_bad_exp = SettlementCase::ckb(
        true,
        vec![bad_exp_htlc],
        Some(50_000_000_000),
        Some(50_000_000_000),
        vec![(0, 0, true)],
        two_thirds,
    );
    let (_, be_succ) = c_bad_exp.args_pair();
    let (in_cell, in_data, tx) = c_bad_exp.build_with_outputs(
        None,
        vec![
            (output(100_000_000_000, be_succ), vec![]),
            (output(99_999_000_000, vec![0u8; 20]), vec![]),
        ],
    );
    assert!(c_bad_exp
        .verify_with(&in_cell, &in_data, tx, false)
        .unwrap_err()
        .reason
        .contains("non-timestamp or invalid expiry"));

    // G3: derived settlement with non-zero since, 1x party delay (2/3 rejected), 1/3 preimage delay (0.5 rejected).
    let mut c_derived = SettlementCase::ckb(
        true,
        vec![],
        Some(500),
        Some(500),
        vec![(0xFF, 0, true)],
        full,
    );
    c_derived.derived_input = true;
    c_derived.input_cap = 100_000_000_000;
    let (_, d_succ) = c_derived.args_pair();
    let (in_cell, in_data, tx) = c_derived.build_with_outputs(
        None,
        vec![
            (output(99_999_999_500, d_succ), vec![]),
            (output(41_000_000_000, vec![0u8; 20]), vec![]),
        ],
    );
    assert!(c_derived
        .verify_with(&in_cell, &in_data, tx, true)
        .unwrap_err()
        .reason
        .contains("derived settlement tx input[0].since must be 0"));

    let mut c_party = SettlementCase::ckb(
        true,
        vec![],
        Some(50_000_000_000),
        Some(50_000_000_000),
        vec![(0xFF, 0, true)],
        two_thirds,
    );
    c_party.input_cap = 100_000_000_000;
    let (_, p_succ) = c_party.args_pair();
    let (in_cell, in_data, tx) = c_party.build_with_outputs(
        None,
        vec![
            (output(50_000_000_000, p_succ), vec![]),
            (output(49_999_000_000, vec![0u8; 20]), vec![]),
        ],
    );
    assert!(c_party
        .verify_with(&in_cell, &in_data, tx, true)
        .unwrap_err()
        .reason
        .contains("required delay"));

    let mut c_pre_delay = SettlementCase::ckb(
        true,
        vec![ckb_htlc(false, 100_000_000_000, 100)],
        Some(50_000_000_000),
        Some(50_000_000_000),
        vec![(0, 1, true)],
        delay_epoch_since(0, 1, 2),
    );
    c_pre_delay.has_preimage = true;
    let (_, pd_succ) = c_pre_delay.args_pair();
    let (in_cell, in_data, tx) = c_pre_delay.build_with_outputs(
        None,
        vec![
            (output(100_000_000_000, pd_succ), vec![]),
            (output(99_999_000_000, vec![0u8; 20]), vec![]),
        ],
    );
    assert!(c_pre_delay
        .verify_with(&in_cell, &in_data, tx, true)
        .unwrap_err()
        .reason
        .contains("required delay"));

    // G4: SHA-256 preimage accepted when matching, rejected when wrong.
    let sha_pre = [0x5A; 32];
    let mut c_sha = SettlementCase::ckb(
        true,
        vec![htlc_bytes(
            false,
            HashAlgorithm::Sha256,
            &sha_pre,
            100_000_000_000,
            100,
        )],
        Some(50_000_000_000),
        Some(50_000_000_000),
        vec![(0, 1, true)],
        one_third,
    );
    c_sha.has_preimage = true;
    c_sha.preimage = sha_pre;
    let (_, sha_succ) = c_sha.args_pair();
    let (in_cell, in_data, tx_ok) = c_sha.build_with_outputs(
        None,
        vec![
            (output(100_000_000_000, sha_succ.clone()), vec![]),
            (output(99_999_000_000, vec![0u8; 20]), vec![]),
        ],
    );
    assert!(c_sha.verify_with(&in_cell, &in_data, tx_ok, true).is_ok());

    c_sha.preimage = [0x5B; 32];
    let (in_cell, in_data, tx_bad) = c_sha.build_with_outputs(
        None,
        vec![
            (output(100_000_000_000, sha_succ), vec![]),
            (output(99_999_000_000, vec![0u8; 20]), vec![]),
        ],
    );
    assert!(c_sha
        .verify_with(&in_cell, &in_data, tx_bad, true)
        .unwrap_err()
        .reason
        .contains("preimage hash mismatch"));
}

#[test]
fn verify_settlement_udt_conservation_multi_input_and_single_input() {
    let full = delay_epoch_since(3, 0, 1);

    let mut case = SettlementCase::ckb(
        true,
        vec![],
        Some(70),
        Some(30),
        vec![(0xFF, 0, true)],
        full,
    );
    case.input_cap = 300_000_000_000;
    case.udt_input_amount = Some(100);
    let (_, succ_args) = case.args_pair();
    let min_cap = udt_output(0, succ_args.clone())
        .occupied_capacity(Capacity::bytes(16).unwrap())
        .unwrap()
        .as_u64();

    // Multi-input UDT settlement: 100 commitment UDT + extra wallet input -> 70 successor + 30 payout + 10 change (110 >= 100) passes.
    case.extra_inputs = vec![input_with(1, 0)];
    let (in_cell, in_data, tx_multi_ok) = case.build_with_outputs(
        None,
        vec![
            (
                udt_output(min_cap, succ_args.clone()),
                70u128.to_le_bytes().to_vec(),
            ),
            (
                udt_output(200_000_000_000, vec![0u8; 20]),
                30u128.to_le_bytes().to_vec(),
            ),
            (
                udt_output(200_000_000_000, vec![1u8; 20]),
                10u128.to_le_bytes().to_vec(),
            ),
        ],
    );
    assert!(
        case.verify_with(&in_cell, &in_data, tx_multi_ok, true)
            .is_ok(),
        "multi-input UDT settlement with extra UDT change output should pass"
    );

    // Multi-input UDT settlement that burns commitment UDT (70 + 20 = 90 < 100) is rejected.
    let (in_cell, in_data, tx_multi_burn) = case.build_with_outputs(
        None,
        vec![
            (
                udt_output(min_cap, succ_args.clone()),
                70u128.to_le_bytes().to_vec(),
            ),
            (
                udt_output(200_000_000_000, vec![0u8; 20]),
                20u128.to_le_bytes().to_vec(),
            ),
        ],
    );
    assert!(case
        .verify_with(&in_cell, &in_data, tx_multi_burn, true)
        .unwrap_err()
        .reason
        .contains("UDT settlement outputs sum"));

    // Single-input UDT settlement with total_out_udt != input_amount (110 > 100 and 90 < 100) is still rejected.
    case.extra_inputs.clear();
    for extra_out in [10u128, 0u128] {
        let outputs = if extra_out > 0 {
            vec![
                (
                    udt_output(min_cap, succ_args.clone()),
                    70u128.to_le_bytes().to_vec(),
                ),
                (
                    udt_output(200_000_000_000, vec![0u8; 20]),
                    30u128.to_le_bytes().to_vec(),
                ),
                (
                    udt_output(200_000_000_000, vec![1u8; 20]),
                    extra_out.to_le_bytes().to_vec(),
                ),
            ]
        } else {
            vec![
                (
                    udt_output(min_cap, succ_args.clone()),
                    70u128.to_le_bytes().to_vec(),
                ),
                (
                    udt_output(200_000_000_000, vec![0u8; 20]),
                    20u128.to_le_bytes().to_vec(),
                ),
            ]
        };
        let (in_cell, in_data, tx_single_bad) = case.build_with_outputs(None, outputs);
        assert!(case
            .verify_with(&in_cell, &in_data, tx_single_bad, true)
            .unwrap_err()
            .reason
            .contains("UDT settlement outputs sum"));
    }
}

#[test]
fn verify_settlement_ckb_successor_rejects_type_script_and_non_empty_data() {
    let full = delay_epoch_since(3, 0, 1);
    let case = SettlementCase::ckb(
        true,
        vec![],
        Some(150_000_000_000),
        Some(50_000_000_000),
        vec![(0xFF, 0, true)],
        full,
    );
    let (_, succ_args) = case.args_pair();

    // CKB settlement whose successor output[0] has a non-None type_ script is rejected.
    let (in_cell, in_data, tx_with_type) = case.build_with_outputs(
        None,
        vec![
            (udt_output(150_000_000_000, succ_args.clone()), vec![]),
            (output(49_999_000_000, vec![0u8; 20]), vec![]),
        ],
    );
    assert!(
        case.verify_with(&in_cell, &in_data, tx_with_type, true)
            .is_err(),
        "CKB successor output[0] with non-None type script must be rejected"
    );

    // CKB settlement whose successor output[0] has non-empty outputs_data[0] is rejected.
    let (in_cell, in_data, tx_with_data) = case.build_with_outputs(
        None,
        vec![
            (output(150_000_000_000, succ_args), vec![0xAA]),
            (output(49_999_000_000, vec![0u8; 20]), vec![]),
        ],
    );
    assert!(
        case.verify_with(&in_cell, &in_data, tx_with_data, true)
            .is_err(),
        "CKB successor output[0] with non-empty outputs_data[0] must be rejected"
    );
}

#[test]
fn verify_rejects_missing_inputs_cell_deps_and_funding_spend_witness() {
    let default_dep = CellDep::default();

    // Valid funding tx with input and cell_dep.
    let valid_funding = TransactionView::new_advanced_builder()
        .cell_dep(default_dep.clone())
        .input(input_with(0, 0))
        .output(output(200_000_000_000, vec![0u8; 20]))
        .output_data(Bytes::default())
        .build();
    assert!(CheckedTx::verify_funding(valid_funding.clone()).is_ok());

    // Removing inputs from valid funding tx must be rejected.
    let no_inputs_funding = valid_funding
        .as_advanced_builder()
        .set_inputs(vec![])
        .build();
    assert!(CheckedTx::verify_funding(no_inputs_funding)
        .unwrap_err()
        .reason
        .contains("no inputs"));

    // Removing cell_deps from valid funding tx must be rejected.
    let no_deps_funding = valid_funding
        .as_advanced_builder()
        .set_cell_deps(vec![])
        .build();
    assert!(CheckedTx::verify_funding(no_deps_funding)
        .unwrap_err()
        .reason
        .contains("empty cell_deps"));

    // Valid commitment tx with input, cell_dep, and Schnorr witness.
    let valid_commit = sign_funding_tx(
        TransactionView::new_advanced_builder()
            .cell_dep(default_dep.clone())
            .input(input_with(0, 0))
            .output(output(200_000_000_000, commitment_args(false, None)))
            .output_data(Bytes::default())
            .build(),
    );
    assert!(CheckedTx::verify_commitment(valid_commit.clone()).is_ok());

    // Removing cell_deps from valid commitment tx must be rejected.
    let no_deps_commit = valid_commit
        .as_advanced_builder()
        .set_cell_deps(vec![])
        .build();
    assert!(CheckedTx::verify_commitment(no_deps_commit)
        .unwrap_err()
        .reason
        .contains("empty cell_deps"));

    // Removing witness from valid commitment tx must be rejected.
    let no_witness_commit = valid_commit
        .as_advanced_builder()
        .set_witnesses(vec![])
        .build();
    assert!(CheckedTx::verify_commitment(no_witness_commit)
        .unwrap_err()
        .reason
        .contains("must have exactly 1 witness"));

    // Valid cooperative-close tx with input, cell_dep, and Schnorr witness.
    let valid_close = sign_funding_tx(
        TransactionView::new_advanced_builder()
            .cell_dep(default_dep)
            .input(input_with(0, 0))
            .output(output(100_000_000_000, vec![1u8; 20]))
            .output_data(Bytes::default())
            .output(output(100_000_000_000, vec![2u8; 20]))
            .output_data(Bytes::default())
            .build(),
    );
    assert!(CheckedTx::verify_cooperative_close(valid_close.clone()).is_ok());

    // Removing cell_deps from valid cooperative-close tx must be rejected.
    let no_deps_close = valid_close
        .as_advanced_builder()
        .set_cell_deps(vec![])
        .build();
    assert!(CheckedTx::verify_cooperative_close(no_deps_close)
        .unwrap_err()
        .reason
        .contains("empty cell_deps"));

    // Removing witness from valid cooperative-close tx must be rejected.
    let no_witness_close = valid_close
        .as_advanced_builder()
        .set_witnesses(vec![])
        .build();
    assert!(CheckedTx::verify_cooperative_close(no_witness_close)
        .unwrap_err()
        .reason
        .contains("must have exactly 1 witness"));
}
