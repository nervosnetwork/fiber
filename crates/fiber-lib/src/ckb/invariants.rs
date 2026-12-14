//! Type-enforced pre-broadcast transaction invariant checks.
//!
//! [`CheckedTx`] wraps a [`TransactionView`] with private fields so that no caller outside this
//! module can construct one directly. Every transaction broadcast boundary in Fiber
//! (`CkbChainMessage::SendTx` and watchtower `send_checked_transaction`) requires a [`CheckedTx`],
//! ensuring that production, E2E, and unit-test transactions all pass through the same explicit
//! contract-invariant checks before leaving the node.

use std::collections::HashSet;

use ckb_hash::blake2b_256;
use ckb_sdk::{Since, SinceType};
use ckb_types::{
    core::{Capacity, EpochNumberWithFraction, TransactionView},
    packed::{Byte32, CellOutput},
    prelude::*,
};
use fiber_types::{channel_v2_validation::XUDT_COMPATIBLE_WITNESS, ChannelFeatures, HashAlgorithm};
use secp256k1::{schnorr::Signature as SchnorrSignature, XOnlyPublicKey, SECP256K1};
use thiserror::Error;
use tracing::error;

use crate::utils::tx::compute_tx_message;

#[cfg(test)]
mod tests;

/// Length of a revocation witness: 16B xUDT prefix + 1B marker (`0x00`) + 8B commitment number
/// + 32B x-only aggregated pubkey + 64B Schnorr signature.
const REVOCATION_WITNESS_LEN: usize = XUDT_COMPATIBLE_WITNESS.len() + 1 + 8 + 32 + 64;

/// Length of a `funding-lock` witness: 16B xUDT prefix + 32B x-only pubkey + 64B Schnorr sig.
const FUNDING_LOCK_WITNESS_LEN: usize = XUDT_COMPATIBLE_WITNESS.len() + 32 + 64;

/// Kind of on-chain transaction validated into a [`CheckedTx`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckedTxKind {
    /// Channel funding transaction.
    Funding,
    /// Force-close commitment transaction.
    Commitment,
    /// Cooperative channel shutdown transaction.
    CooperativeClose,
    /// Watchtower revocation (penalty) transaction.
    Revocation,
    /// Watchtower commitment settlement (TLC or party balance) transaction.
    Settlement,
    /// Generic transaction constructed in unit tests.
    #[cfg(test)]
    TestGeneric,
}

/// Error returned when a transaction violates a pre-broadcast invariant.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
#[error("transaction invariant violation ({kind:?}, tx={tx_hash:#x}): {reason}")]
pub struct TxInvariantViolation {
    /// Transaction kind being validated.
    pub kind: CheckedTxKind,
    /// Hash of the offending transaction.
    pub tx_hash: Byte32,
    /// Human-readable invariant failure reason.
    pub reason: String,
}

/// Context required to verify watchtower settlement transaction invariants.
pub struct SettlementTxInvariantContext<'a, F> {
    /// Whether this settlement spends the remote party's commitment transaction.
    pub for_remote: bool,
    /// Current chain median time in milliseconds.
    pub current_time: u64,
    /// Number of tracked pending TLCs expected to match `witness[0]`.
    pub expected_pending_tlc_count: usize,
    /// The live commitment cell output being spent by `inputs[0]`.
    pub input_output: &'a CellOutput,
    /// The live commitment cell output data being spent by `inputs[0]`.
    pub input_data: &'a [u8],
    /// Callback returning `true` when the watchtower holds a verified preimage for pending TLC `i`.
    pub has_verified_preimage: F,
}

/// A CKB transaction that has passed Fiber's pre-broadcast invariant checks.
///
/// The inner [`TransactionView`] is private so callers must use one of the typed `verify_*`
/// constructors before passing a transaction to `CkbChainMessage::SendTx` or watchtower
/// broadcast helpers.
#[derive(Clone, Debug)]
pub struct CheckedTx {
    tx: TransactionView,
    kind: CheckedTxKind,
}

impl CheckedTx {
    /// Returns a reference to the verified transaction.
    pub fn as_tx(&self) -> &TransactionView {
        &self.tx
    }

    /// Consumes this wrapper and returns the verified transaction.
    pub fn into_tx(self) -> TransactionView {
        self.tx
    }

    /// Returns the transaction kind that was verified.
    pub fn kind(&self) -> CheckedTxKind {
        self.kind
    }

    /// Returns the hash of the verified transaction.
    pub fn hash(&self) -> Byte32 {
        self.tx.hash()
    }

    /// Verifies invariants for a channel funding transaction.
    pub fn verify_funding(tx: TransactionView) -> Result<Self, TxInvariantViolation> {
        verify_common_structure(&tx, CheckedTxKind::Funding)?;
        let Some(output0) = tx.outputs().get(0) else {
            return Err(fail(
                &tx,
                CheckedTxKind::Funding,
                "funding tx missing output[0]",
            ));
        };
        let args = output0.lock().args().raw_data();
        if args.len() != 20 {
            return Err(fail(
                &tx,
                CheckedTxKind::Funding,
                format!(
                    "funding output[0] lock args length {} != 20 (funding-lock panics on < 20B)",
                    args.len()
                ),
            ));
        }
        let data0 = tx
            .outputs_data()
            .get(0)
            .expect("outputs_data length verified")
            .raw_data();
        verify_asset_data_layout(&tx, CheckedTxKind::Funding, 0, &output0, &data0)?;
        Ok(Self {
            tx,
            kind: CheckedTxKind::Funding,
        })
    }

    /// Verifies invariants for a force-close commitment transaction.
    pub fn verify_commitment(tx: TransactionView) -> Result<Self, TxInvariantViolation> {
        verify_common_structure(&tx, CheckedTxKind::Commitment)?;
        verify_funding_spend_inputs(&tx, CheckedTxKind::Commitment)?;
        if tx.outputs().len() != 1 {
            return Err(fail(
                &tx,
                CheckedTxKind::Commitment,
                format!(
                    "commitment tx must have exactly 1 output, got {}",
                    tx.outputs().len()
                ),
            ));
        }
        let output0 = tx.outputs().get(0).expect("output length == 1");
        let args = output0.lock().args().raw_data();
        if args.len() != 57 && args.len() != 58 {
            return Err(fail(
                &tx,
                CheckedTxKind::Commitment,
                format!(
                    "commitment output[0] lock args length {} is neither 57 nor 58",
                    args.len()
                ),
            ));
        }
        if args[56] != 0x00 {
            return Err(fail(
                &tx,
                CheckedTxKind::Commitment,
                format!(
                    "initial commitment output[0] expected args[56] == 0x00, got 0x{:02x}",
                    args[56]
                ),
            ));
        }
        if args.len() == 58 && ChannelFeatures::from_bits(args[57]).is_err() {
            return Err(fail(
                &tx,
                CheckedTxKind::Commitment,
                format!(
                    "commitment output[0] invalid feature byte 0x{:02x}",
                    args[57]
                ),
            ));
        }
        let raw_delay = u64::from_le_bytes(args[20..28].try_into().unwrap());
        verify_valid_delay_epoch(&tx, CheckedTxKind::Commitment, raw_delay)?;

        let data0 = tx
            .outputs_data()
            .get(0)
            .expect("outputs_data length verified")
            .raw_data();
        verify_asset_data_layout(&tx, CheckedTxKind::Commitment, 0, &output0, &data0)?;
        verify_funding_spend_witness(&tx, CheckedTxKind::Commitment)?;
        Ok(Self {
            tx,
            kind: CheckedTxKind::Commitment,
        })
    }

    /// Verifies invariants for a cooperative shutdown transaction.
    pub fn verify_cooperative_close(tx: TransactionView) -> Result<Self, TxInvariantViolation> {
        verify_common_structure(&tx, CheckedTxKind::CooperativeClose)?;
        verify_funding_spend_inputs(&tx, CheckedTxKind::CooperativeClose)?;
        if tx.outputs().len() != 2 {
            return Err(fail(
                &tx,
                CheckedTxKind::CooperativeClose,
                format!(
                    "cooperative close tx must have exactly 2 outputs, got {}",
                    tx.outputs().len()
                ),
            ));
        }
        let output0 = tx.outputs().get(0).expect("output length == 2");
        let output1 = tx.outputs().get(1).expect("output length == 2");
        if output0.type_() != output1.type_() {
            return Err(fail(
                &tx,
                CheckedTxKind::CooperativeClose,
                "cooperative close outputs have mismatched type scripts",
            ));
        }
        for (i, output) in [output0, output1].into_iter().enumerate() {
            let data = tx
                .outputs_data()
                .get(i)
                .expect("outputs_data length verified")
                .raw_data();
            verify_asset_data_layout(&tx, CheckedTxKind::CooperativeClose, i, &output, &data)?;
        }
        verify_funding_spend_witness(&tx, CheckedTxKind::CooperativeClose)?;
        Ok(Self {
            tx,
            kind: CheckedTxKind::CooperativeClose,
        })
    }

    /// Verifies invariants for a watchtower revocation transaction.
    pub fn verify_revocation(tx: TransactionView) -> Result<Self, TxInvariantViolation> {
        verify_common_structure(&tx, CheckedTxKind::Revocation)?;
        let input0_since: u64 = tx
            .inputs()
            .get(0)
            .expect("inputs non-empty")
            .since()
            .unpack();
        if input0_since != 0 {
            return Err(fail(
                &tx,
                CheckedTxKind::Revocation,
                format!("revocation tx input[0] must not be timelocked (since={input0_since})"),
            ));
        }
        let Some(witness0) = tx.witnesses().get(0) else {
            return Err(fail(
                &tx,
                CheckedTxKind::Revocation,
                "revocation tx missing witness[0]",
            ));
        };
        let raw = witness0.raw_data();
        if !raw.starts_with(&XUDT_COMPATIBLE_WITNESS) {
            return Err(fail(
                &tx,
                CheckedTxKind::Revocation,
                "revocation tx witness[0] missing XUDT_COMPATIBLE_WITNESS prefix",
            ));
        }
        if raw.len() != REVOCATION_WITNESS_LEN || raw[XUDT_COMPATIBLE_WITNESS.len()] != 0x00 {
            return Err(fail(
                &tx,
                CheckedTxKind::Revocation,
                format!(
                    "revocation tx witness[0] invalid length ({}) or unlock marker",
                    raw.len()
                ),
            ));
        }
        let pubkey_start = XUDT_COMPATIBLE_WITNESS.len() + 1 + 8;
        let sig_start = pubkey_start + 32;
        if raw[pubkey_start..sig_start] == [0u8; 32]
            || raw[sig_start..REVOCATION_WITNESS_LEN] == [0u8; 64]
        {
            return Err(fail(
                &tx,
                CheckedTxKind::Revocation,
                "revocation tx witness[0] contains zeroed pubkey or signature",
            ));
        }
        Ok(Self {
            tx,
            kind: CheckedTxKind::Revocation,
        })
    }

    /// Verifies invariants for a finalized watchtower settlement transaction (TLC or party balance
    /// unlock).
    ///
    /// Enforces `commitment-lock` safety invariants including:
    /// - `two_parties_all_settled` pending-TLC protection (never settling `0xFE`/`0xFF` while the
    ///   counterparty slot is non-zero and any unexpired, locally refundable, or preimage-claimable
    ///   TLC remains);
    /// - Party unlock direction, uniqueness, ordering, and non-zero own balance slot;
    /// - HTLC unlock bounds, ascending order, direction, and global expiry-`since` mode safety;
    /// - No `saturating_sub` underflow, exact successor `output[0]` amount/capacity/lock script,
    ///   UDT conservation (no silent burn), and non-zero unlock signatures.
    pub fn verify_settlement<F: Fn(usize) -> bool>(
        tx: TransactionView,
        ctx: SettlementTxInvariantContext<'_, F>,
    ) -> Result<Self, TxInvariantViolation> {
        verify_common_structure(&tx, CheckedTxKind::Settlement)?;
        verify_settlement_witness_invariants(&tx, &ctx, true)?;
        Ok(Self {
            tx,
            kind: CheckedTxKind::Settlement,
        })
    }

    /// Verifies basic structural invariants for generic unit-test transactions.
    #[cfg(test)]
    pub fn verify_for_test(tx: TransactionView) -> Result<Self, TxInvariantViolation> {
        verify_common_structure(&tx, CheckedTxKind::TestGeneric)?;
        Ok(Self {
            tx,
            kind: CheckedTxKind::TestGeneric,
        })
    }
}

/// Verifies settlement witness and safety invariants on an unsigned external-signer settlement
/// template before queueing it for signing.
///
/// Unlike [`CheckedTx::verify_settlement`], this allows sub-occupied payout capacities, zero
/// placeholder signatures, and omitted auxiliary expiry-`since` inputs on unsigned templates
/// (waiting for the external wallet to fund and sign).
pub fn verify_settlement_template<F: Fn(usize) -> bool>(
    tx: &TransactionView,
    ctx: &SettlementTxInvariantContext<'_, F>,
) -> Result<(), TxInvariantViolation> {
    if tx.inputs().is_empty() {
        return Err(fail(
            tx,
            CheckedTxKind::Settlement,
            "transaction has no inputs",
        ));
    }
    if tx.outputs().is_empty() || tx.outputs().len() != tx.outputs_data().len() {
        return Err(fail(
            tx,
            CheckedTxKind::Settlement,
            "settlement template has invalid outputs or outputs_data",
        ));
    }
    verify_settlement_witness_invariants(tx, ctx, false)
}

struct ParsedUnlock<'a> {
    unlock_type: u8,
    with_preimage: u8,
    signature: &'a [u8],
    preimage: Option<&'a [u8]>,
}

fn verify_settlement_witness_invariants<F: Fn(usize) -> bool>(
    tx: &TransactionView,
    ctx: &SettlementTxInvariantContext<'_, F>,
    finalized: bool,
) -> Result<(), TxInvariantViolation> {
    let Some(witness0) = tx.witnesses().get(0) else {
        return Err(fail(
            tx,
            CheckedTxKind::Settlement,
            "settlement tx missing witness[0]",
        ));
    };
    let raw = witness0.raw_data();
    if raw.len() <= XUDT_COMPATIBLE_WITNESS.len() + 2 || !raw.starts_with(&XUDT_COMPATIBLE_WITNESS)
    {
        return Err(fail(
            tx,
            CheckedTxKind::Settlement,
            "settlement tx witness[0] missing XUDT_COMPATIBLE_WITNESS prefix",
        ));
    }
    let body = &raw[XUDT_COMPATIBLE_WITNESS.len()..];
    if body[0] != 0x01 {
        return Err(fail(
            tx,
            CheckedTxKind::Settlement,
            format!(
                "settlement tx witness[0] expected settlement marker 0x01, got 0x{:02x}",
                body[0]
            ),
        ));
    }

    let pending_htlc_count = usize::from(body[1]);
    let htlc_len = 65 + ChannelFeatures::PAYMENT_HASH_LEN;
    let htlcs_start = 2;
    let htlcs_end = htlcs_start + pending_htlc_count * htlc_len;
    let balances_end = htlcs_end + 72;
    if body.len() < balances_end {
        return Err(fail(
            tx,
            CheckedTxKind::Settlement,
            "settlement tx witness[0] truncated before balance slots",
        ));
    }

    let htlcs_bytes = &body[htlcs_start..htlcs_end];
    let remote_slot = &body[htlcs_end..htlcs_end + 36];
    let local_slot = &body[htlcs_end + 36..balances_end];

    // Verify input commitment cell lock args V2 format, derived flag, delay_epoch, and witness hash.
    let input_args = ctx.input_output.lock().args().raw_data();
    if input_args.len() != 58 || ChannelFeatures::from_lock_args(&input_args).is_err() {
        return Err(fail(
            tx,
            CheckedTxKind::Settlement,
            format!(
                "settlement input cell lock args invalid for V2 commitment (len={})",
                input_args.len()
            ),
        ));
    }
    if input_args[56] != 0x00 && input_args[56] != 0x01 {
        return Err(fail(
            tx,
            CheckedTxKind::Settlement,
            format!(
                "settlement input cell lock args[56] expected 0x00 or 0x01, got 0x{:02x}",
                input_args[56]
            ),
        ));
    }
    let witness_hash = blake2b_256(&body[1..balances_end]);
    if witness_hash[0..20] != input_args[36..56] {
        return Err(fail(
            tx,
            CheckedTxKind::Settlement,
            "settlement tx witness[0] state hash does not match input cell lock args[36..56]",
        ));
    }
    let raw_delay = u64::from_le_bytes(input_args[20..28].try_into().unwrap());
    let delay_epoch = verify_valid_delay_epoch(tx, CheckedTxKind::Settlement, raw_delay)?;

    let mut unlocks = Vec::new();
    let mut cursor = balances_end;
    while cursor < body.len() {
        if cursor + 2 > body.len() {
            return Err(fail(
                tx,
                CheckedTxKind::Settlement,
                "settlement tx witness[0] truncated unlock header",
            ));
        }
        let unlock_type = body[cursor];
        let with_preimage = body[cursor + 1];
        let entry_len = match with_preimage {
            0 => 2 + 65,
            1 => 2 + 65 + 32,
            _ => {
                return Err(fail(
                    tx,
                    CheckedTxKind::Settlement,
                    format!("settlement tx witness[0] invalid with_preimage flag {with_preimage}"),
                ));
            }
        };
        if cursor + entry_len > body.len() {
            return Err(fail(
                tx,
                CheckedTxKind::Settlement,
                "settlement tx witness[0] truncated unlock payload",
            ));
        }
        let signature = &body[cursor + 2..cursor + 67];
        if finalized && signature == [0u8; 65] {
            return Err(fail(
                tx,
                CheckedTxKind::Settlement,
                format!(
                    "finalized settlement tx has zero signature for unlock 0x{unlock_type:02x}"
                ),
            ));
        }
        let preimage = (with_preimage == 1).then(|| &body[cursor + 67..cursor + 99]);
        unlocks.push(ParsedUnlock {
            unlock_type,
            with_preimage,
            signature,
            preimage,
        });
        cursor += entry_len;
    }

    if unlocks.is_empty() {
        return Err(fail(
            tx,
            CheckedTxKind::Settlement,
            "settlement tx witness[0] contains no unlocks",
        ));
    }

    // Validate party unlock uniqueness, position, direction, and non-zero own slot (C-P0-6).
    let expected_party_unlock = if ctx.for_remote { 0xFFu8 } else { 0xFEu8 };
    let (our_slot, counterparty_slot) = if ctx.for_remote {
        (local_slot, remote_slot)
    } else {
        (remote_slot, local_slot)
    };
    let party_unlock_positions: Vec<usize> = unlocks
        .iter()
        .enumerate()
        .filter_map(|(idx, u)| (u.unlock_type >= 0xFE).then_some(idx))
        .collect();
    if party_unlock_positions.len() > 1 {
        return Err(fail(
            tx,
            CheckedTxKind::Settlement,
            "settlement tx contains multiple party balance unlocks",
        ));
    }
    let has_party_unlock = if let Some(&pos) = party_unlock_positions.first() {
        if pos + 1 != unlocks.len() {
            return Err(fail(
                tx,
                CheckedTxKind::Settlement,
                "party balance unlock must be the last unlock entry",
            ));
        }
        let party_unlock = &unlocks[pos];
        if party_unlock.unlock_type != expected_party_unlock {
            return Err(fail(
                tx,
                CheckedTxKind::Settlement,
                format!(
                    "party unlock 0x{:02x} does not match expected local slot 0x{:02x}",
                    party_unlock.unlock_type, expected_party_unlock
                ),
            ));
        }
        if party_unlock.with_preimage != 0 {
            return Err(fail(
                tx,
                CheckedTxKind::Settlement,
                "party balance unlock must have with_preimage == 0",
            ));
        }
        if our_slot == [0u8; 36] {
            return Err(fail(
                tx,
                CheckedTxKind::Settlement,
                "party balance unlock attempted against already-zeroed own balance slot",
            ));
        }
        true
    } else {
        false
    };

    // Validate HTLC unlock bounds, strict ascending order, direction, and mode consistency (C-P0-4, C-P1-3).
    let mut prev_htlc_idx: Option<usize> = None;
    let mut htlc_unlock_mode: Option<u8> = None;
    let mut max_unlocked_expiry_secs: Option<u64> = None;
    let mut total_unlocked: u128 = 0;

    for u in unlocks.iter().filter(|u| u.unlock_type < 0xFE) {
        let idx = usize::from(u.unlock_type);
        if idx >= pending_htlc_count {
            return Err(fail(
                tx,
                CheckedTxKind::Settlement,
                format!("HTLC unlock index {idx} out of bounds (pending={pending_htlc_count})"),
            ));
        }
        if prev_htlc_idx.is_some_and(|prev| idx <= prev) {
            return Err(fail(
                tx,
                CheckedTxKind::Settlement,
                format!("HTLC unlock indices must be strictly ascending (got {idx})"),
            ));
        }
        prev_htlc_idx = Some(idx);

        if let Some(mode) = htlc_unlock_mode {
            if mode != u.with_preimage {
                return Err(fail(
                    tx,
                    CheckedTxKind::Settlement,
                    "cannot mix preimage and expiry HTLC unlocks in one settlement tx",
                ));
            }
        } else {
            htlc_unlock_mode = Some(u.with_preimage);
        }

        let htlc_bytes = &htlcs_bytes[idx * htlc_len..(idx + 1) * htlc_len];
        let is_offered = (htlc_bytes[0] & 0b0000_0001) == 0;
        let payment_amount = u128::from_le_bytes(htlc_bytes[1..17].try_into().unwrap());
        let raw_expiry = u64::from_le_bytes(htlc_bytes[htlc_len - 8..htlc_len].try_into().unwrap());
        total_unlocked = total_unlocked.checked_add(payment_amount).ok_or_else(|| {
            fail(
                tx,
                CheckedTxKind::Settlement,
                "unlocked HTLC amount sum overflow",
            )
        })?;

        if is_offered == ctx.for_remote {
            // Locally refundable timeout TLC.
            if u.with_preimage != 0 {
                return Err(fail(
                    tx,
                    CheckedTxKind::Settlement,
                    format!("locally refundable HTLC #{idx} must use expiry unlock (with_preimage == 0)"),
                ));
            }
            let Some(expiry_secs) = absolute_expiry_secs(raw_expiry) else {
                return Err(fail(
                    tx,
                    CheckedTxKind::Settlement,
                    format!("unlocked timeout HTLC #{idx} has non-timestamp or invalid expiry"),
                ));
            };
            let Some(expiry_ms) = expiry_secs.checked_mul(1000) else {
                return Err(fail(
                    tx,
                    CheckedTxKind::Settlement,
                    format!("unlocked timeout HTLC #{idx} expiry overflow"),
                ));
            };
            if ctx.current_time <= expiry_ms {
                return Err(fail(
                    tx,
                    CheckedTxKind::Settlement,
                    format!(
                        "unlocked timeout HTLC #{idx} has not expired ({} <= {expiry_ms})",
                        ctx.current_time
                    ),
                ));
            }
            max_unlocked_expiry_secs =
                Some(max_unlocked_expiry_secs.map_or(expiry_secs, |cur| cur.max(expiry_secs)));
        } else {
            // Preimage-claimable TLC.
            if u.with_preimage != 1 {
                return Err(fail(
                    tx,
                    CheckedTxKind::Settlement,
                    format!("preimage-claimable HTLC #{idx} must use preimage unlock (with_preimage == 1)"),
                ));
            }
            let preimage = u
                .preimage
                .expect("with_preimage == 1 includes 32-byte preimage");
            let hash_algo = if ((htlc_bytes[0] >> 1) & 1) == 0 {
                HashAlgorithm::CkbHash
            } else {
                HashAlgorithm::Sha256
            };
            let digest = hash_algo.hash(preimage);
            let expected_hash = &htlc_bytes[17..17 + ChannelFeatures::PAYMENT_HASH_LEN];
            if &digest[..ChannelFeatures::PAYMENT_HASH_LEN] != expected_hash {
                return Err(fail(
                    tx,
                    CheckedTxKind::Settlement,
                    format!("preimage hash mismatch for HTLC #{idx}"),
                ));
            }
        }
    }

    // Reject reserved since flags on all inputs.
    for (i, input) in tx.inputs().into_iter().enumerate() {
        let raw: u64 = input.since().unpack();
        if !Since::from_raw_value(raw).flags_is_valid() {
            return Err(fail(
                tx,
                CheckedTxKind::Settlement,
                format!("settlement tx input[{i}] has invalid reserved since flags (0x{raw:016x})"),
            ));
        }
    }

    // Enforce inputs[0].since relative delay_epoch on first settlement and 0 on derived settlement.
    let input0_since: u64 = tx
        .inputs()
        .get(0)
        .expect("inputs non-empty")
        .since()
        .unpack();
    if input_args[56] == 0x00 {
        let actual_delay = parse_relative_delay_epoch(input0_since).map_err(|reason| {
            fail(
                tx,
                CheckedTxKind::Settlement,
                format!("first settlement tx input[0].since invalid: {reason}"),
            )
        })?;
        let required_delay = if has_party_unlock {
            delay_epoch
        } else {
            match htlc_unlock_mode {
                Some(0) => mul_epoch_fraction(delay_epoch, 2, 3).ok_or_else(|| {
                    fail(
                        tx,
                        CheckedTxKind::Settlement,
                        "delay_epoch * 2/3 arithmetic overflow",
                    )
                })?,
                Some(1) => mul_epoch_fraction(delay_epoch, 1, 3).ok_or_else(|| {
                    fail(
                        tx,
                        CheckedTxKind::Settlement,
                        "delay_epoch * 1/3 arithmetic overflow",
                    )
                })?,
                _ => delay_epoch,
            }
        };
        if actual_delay.to_rational() < required_delay.to_rational() {
            return Err(fail(
                tx,
                CheckedTxKind::Settlement,
                format!(
                    "first settlement tx input[0].since ({actual_delay}) < required delay ({required_delay})"
                ),
            ));
        }
    } else if input0_since != 0 {
        return Err(fail(
            tx,
            CheckedTxKind::Settlement,
            format!("derived settlement tx input[0].since must be 0, got 0x{input0_since:016x}"),
        ));
    }

    // Check global `load_expiry_raw_since_value()` mode-switch safety (C-P0-4).
    let first_abs_ts_secs = tx.inputs().into_iter().find_map(|input| {
        let raw: u64 = input.since().unpack();
        let since = Since::from_raw_value(raw);
        if !since.flags_is_valid() || !since.is_absolute() {
            return None;
        }
        match since.extract_metric() {
            Some((SinceType::Timestamp, secs)) => Some(secs),
            _ => None,
        }
    });
    match htlc_unlock_mode {
        Some(1) => {
            if let Some(ts_secs) = first_abs_ts_secs {
                return Err(fail(
                    tx,
                    CheckedTxKind::Settlement,
                    format!(
                        "preimage HTLC unlock must not carry an absolute-timestamp input since ({ts_secs}s)"
                    ),
                ));
            }
        }
        Some(0) if finalized => {
            let required_secs = max_unlocked_expiry_secs.expect("expiry unlock sets max expiry");
            match first_abs_ts_secs {
                Some(actual_secs) if actual_secs >= required_secs => {}
                Some(actual_secs) => {
                    return Err(fail(
                        tx,
                        CheckedTxKind::Settlement,
                        format!(
                            "first absolute-timestamp input since ({actual_secs}s) < required HTLC expiry ({required_secs}s)"
                        ),
                    ));
                }
                None => {
                    return Err(fail(
                        tx,
                        CheckedTxKind::Settlement,
                        "finalized expiry HTLC unlock missing an absolute-timestamp input since",
                    ));
                }
            }
        }
        _ => {}
    }

    if has_party_unlock {
        let party_amount = u128::from_le_bytes(our_slot[20..36].try_into().unwrap());
        total_unlocked = total_unlocked.checked_add(party_amount).ok_or_else(|| {
            fail(
                tx,
                CheckedTxKind::Settlement,
                "unlocked total amount overflow",
            )
        })?;
    }

    let counterparty_unsettled = counterparty_slot != [0u8; 36];
    let two_parties_all_settled = has_party_unlock && !counterparty_unsettled;
    let unlocked_indices: HashSet<usize> = unlocks
        .iter()
        .filter(|u| u.unlock_type < 0xFE)
        .map(|u| usize::from(u.unlock_type))
        .collect();

    // Enforce `two_parties_all_settled` pending-TLC safety invariant.
    if has_party_unlock && counterparty_unsettled {
        if pending_htlc_count != ctx.expected_pending_tlc_count {
            return Err(fail(
                tx,
                CheckedTxKind::Settlement,
                format!(
                    "settlement tx pending HTLC count ({pending_htlc_count}) does not match tracked TLCs ({})",
                    ctx.expected_pending_tlc_count
                ),
            ));
        }

        for (i, htlc_bytes) in htlcs_bytes.chunks_exact(htlc_len).enumerate() {
            if unlocked_indices.contains(&i) {
                continue;
            }
            let htlc_type = htlc_bytes[0];
            let is_offered = (htlc_type & 0b0000_0001) == 0;
            let raw_expiry =
                u64::from_le_bytes(htlc_bytes[htlc_len - 8..htlc_len].try_into().unwrap());
            let Some(expiry_ms) = absolute_expiry_ms(raw_expiry) else {
                return Err(fail(
                    tx,
                    CheckedTxKind::Settlement,
                    format!(
                        "unsafe party settlement tx: remaining pending TLC #{i} has non-timestamp expiry"
                    ),
                ));
            };
            if ctx.current_time <= expiry_ms {
                return Err(fail(
                    tx,
                    CheckedTxKind::Settlement,
                    format!(
                        "unsafe party settlement tx: remaining pending TLC #{i} is unexpired ({} <= {expiry_ms}) while counterparty balance slot is non-zero",
                        ctx.current_time
                    ),
                ));
            }
            if is_offered == ctx.for_remote {
                return Err(fail(
                    tx,
                    CheckedTxKind::Settlement,
                    format!(
                        "unsafe party settlement tx: locally refundable Offered TLC #{i} remains unsettled while counterparty balance slot is non-zero"
                    ),
                ));
            }
            if (ctx.has_verified_preimage)(i) {
                return Err(fail(
                    tx,
                    CheckedTxKind::Settlement,
                    format!(
                        "unsafe party settlement tx: Received TLC #{i} with verified preimage remains unsettled while counterparty balance slot is non-zero"
                    ),
                ));
            }
        }
    }

    // Enforce UDT/CKB conservation, no `saturating_sub` underflow, and successor output[0]
    // lock/capacity/UDT invariants (C-P0-1, C-P0-2, C-P0-3, C-P1-1).
    let is_udt = ctx.input_output.type_().to_opt().is_some();
    let input_amount: u128 = if is_udt {
        if ctx.input_data.len() < 16 {
            return Err(fail(
                tx,
                CheckedTxKind::Settlement,
                "UDT commitment input cell data shorter than 16 bytes",
            ));
        }
        u128::from_le_bytes(ctx.input_data[0..16].try_into().unwrap())
    } else {
        u128::from(Unpack::<u64>::unpack(&ctx.input_output.capacity()))
    };

    if !two_parties_all_settled && total_unlocked > input_amount {
        return Err(fail(
            tx,
            CheckedTxKind::Settlement,
            format!(
                "unlocked amount ({total_unlocked}) exceeds commitment input amount ({input_amount}), which would underflow saturating_sub"
            ),
        ));
    }

    let new_amount = input_amount.saturating_sub(total_unlocked);
    if !two_parties_all_settled && new_amount > 0 {
        if tx.outputs().len() < 2 {
            return Err(fail(
                tx,
                CheckedTxKind::Settlement,
                "non-terminal settlement tx must include both successor commitment cell and payout output",
            ));
        }
        let output0 = tx.outputs().get(0).expect("outputs.len() >= 2");
        if output0.lock().code_hash() != ctx.input_output.lock().code_hash()
            || output0.lock().hash_type() != ctx.input_output.lock().hash_type()
        {
            return Err(fail(
                tx,
                CheckedTxKind::Settlement,
                "successor commitment output[0] lock script code_hash/hash_type differs from input",
            ));
        }
        let remaining_htlc_count = pending_htlc_count - unlocked_indices.len();
        let mut new_settlement_script =
            Vec::with_capacity(1 + remaining_htlc_count * htlc_len + 72);
        new_settlement_script.push(remaining_htlc_count as u8);
        for (i, htlc_bytes) in htlcs_bytes.chunks_exact(htlc_len).enumerate() {
            if !unlocked_indices.contains(&i) {
                new_settlement_script.extend_from_slice(htlc_bytes);
            }
        }
        let party_unlock_type = party_unlock_positions
            .first()
            .map(|&pos| unlocks[pos].unlock_type);
        if party_unlock_type == Some(0xFE) {
            new_settlement_script.extend_from_slice(&[0u8; 36]);
        } else {
            new_settlement_script.extend_from_slice(remote_slot);
        }
        if party_unlock_type == Some(0xFF) {
            new_settlement_script.extend_from_slice(&[0u8; 36]);
        } else {
            new_settlement_script.extend_from_slice(local_slot);
        }
        let expected_new_hash = blake2b_256(&new_settlement_script);

        let output0_args = output0.lock().args().raw_data();
        if output0_args.len() != input_args.len()
            || output0_args[0..36] != input_args[0..36]
            || output0_args[36..56] != expected_new_hash[0..20]
            || output0_args[56] != 0x01
            || output0_args[57..] != input_args[57..]
        {
            return Err(fail(
                tx,
                CheckedTxKind::Settlement,
                "successor commitment output[0] lock args do not match expected updated settlement script",
            ));
        }
        if is_udt {
            if output0.type_() != ctx.input_output.type_() {
                return Err(fail(
                    tx,
                    CheckedTxKind::Settlement,
                    "UDT successor commitment output[0] type script differs from input",
                ));
            }
            let out0_data = tx
                .outputs_data()
                .get(0)
                .expect("outputs_data matches")
                .raw_data();
            if out0_data.len() < 16 {
                return Err(fail(
                    tx,
                    CheckedTxKind::Settlement,
                    "UDT successor commitment output[0] data shorter than 16 bytes",
                ));
            }
            let out0_amount = u128::from_le_bytes(out0_data[0..16].try_into().unwrap());
            if out0_amount != new_amount {
                return Err(fail(
                    tx,
                    CheckedTxKind::Settlement,
                    format!(
                        "UDT successor output[0] amount ({out0_amount}) != expected remaining ({new_amount})"
                    ),
                ));
            }
            let out0_cap: u64 = output0.capacity().unpack();
            let in_cap: u64 = ctx.input_output.capacity().unpack();
            if !has_party_unlock {
                if out0_cap != in_cap {
                    return Err(fail(
                        tx,
                        CheckedTxKind::Settlement,
                        format!(
                            "UDT TLC-only settlement successor capacity ({out0_cap}) != input capacity ({in_cap})"
                        ),
                    ));
                }
            } else {
                let min_cap = output0
                    .occupied_capacity(Capacity::bytes(16).expect("16 bytes"))
                    .map_err(|err| {
                        fail(
                            tx,
                            CheckedTxKind::Settlement,
                            format!("UDT successor occupied capacity overflow: {err}"),
                        )
                    })?
                    .as_u64();
                if out0_cap != min_cap {
                    return Err(fail(
                        tx,
                        CheckedTxKind::Settlement,
                        format!(
                            "UDT party settlement successor capacity ({out0_cap}) != min occupied capacity ({min_cap})"
                        ),
                    ));
                }
            }
        } else {
            let out0_cap = u128::from(Unpack::<u64>::unpack(&output0.capacity()));
            if out0_cap != new_amount {
                return Err(fail(
                    tx,
                    CheckedTxKind::Settlement,
                    format!(
                        "CKB successor output[0] capacity ({out0_cap}) != expected remaining ({new_amount})"
                    ),
                ));
            }
        }
    }

    // UDT conservation across all outputs: prevent silent UDT burn (C-P0-1).
    if is_udt {
        let mut total_out_udt: u128 = 0;
        for (i, (output, data)) in tx
            .outputs()
            .into_iter()
            .zip(tx.outputs_data().into_iter())
            .enumerate()
        {
            if output.type_() == ctx.input_output.type_() {
                let raw_data = data.raw_data();
                if raw_data.len() < 16 {
                    return Err(fail(
                        tx,
                        CheckedTxKind::Settlement,
                        format!("UDT settlement output[{i}] data shorter than 16 bytes"),
                    ));
                }
                let amt = u128::from_le_bytes(raw_data[0..16].try_into().unwrap());
                total_out_udt = total_out_udt.checked_add(amt).ok_or_else(|| {
                    fail(
                        tx,
                        CheckedTxKind::Settlement,
                        "UDT settlement output amount sum overflow",
                    )
                })?;
            }
        }
        if total_out_udt != input_amount {
            return Err(fail(
                tx,
                CheckedTxKind::Settlement,
                format!(
                    "UDT settlement outputs sum ({total_out_udt}) != input amount ({input_amount})"
                ),
            ));
        }
    }

    // Silence unused field warning on signature slice when finalized == false.
    let _ = unlocks.first().map(|u| u.signature.len());

    Ok(())
}

fn verify_common_structure(
    tx: &TransactionView,
    kind: CheckedTxKind,
) -> Result<(), TxInvariantViolation> {
    // Unit-test `MockChainActor::Fund` synthesizes coinbase-style 0-input funding txs;
    // all production funding txs and all non-funding txs must have at least one input.
    #[cfg(test)]
    let allow_empty_inputs = matches!(kind, CheckedTxKind::Funding | CheckedTxKind::TestGeneric);
    #[cfg(not(test))]
    let allow_empty_inputs = false;
    if !allow_empty_inputs && tx.inputs().is_empty() {
        return Err(fail(tx, kind, "transaction has no inputs"));
    }

    // Check for duplicate input OutPoints (C-P1-5 / F-P1-3).
    let mut seen_inputs = HashSet::with_capacity(tx.inputs().len());
    for input in tx.inputs() {
        if !seen_inputs.insert(input.previous_output()) {
            return Err(fail(
                tx,
                kind,
                "transaction contains duplicate input outpoint",
            ));
        }
    }

    // Check for duplicate CellDeps (F-P0-4); in production also require non-empty cell_deps.
    #[cfg(not(test))]
    if tx.cell_deps().is_empty() {
        return Err(fail(tx, kind, "transaction has empty cell_deps"));
    }
    let mut seen_deps = HashSet::with_capacity(tx.cell_deps().len());
    for dep in tx.cell_deps() {
        if !seen_deps.insert(dep) {
            return Err(fail(tx, kind, "transaction contains duplicate cell_dep"));
        }
    }

    if tx.outputs().is_empty() {
        return Err(fail(tx, kind, "transaction has no outputs"));
    }
    if tx.outputs().len() != tx.outputs_data().len() {
        return Err(fail(
            tx,
            kind,
            format!(
                "outputs length ({}) != outputs_data length ({})",
                tx.outputs().len(),
                tx.outputs_data().len()
            ),
        ));
    }
    for (i, (output, data)) in tx
        .outputs()
        .into_iter()
        .zip(tx.outputs_data().into_iter())
        .enumerate()
    {
        let cap: u64 = output.capacity().unpack();
        let data_cap = Capacity::bytes(data.raw_data().len()).map_err(|err| {
            fail(
                tx,
                kind,
                format!("output[{i}] data capacity overflow: {err}"),
            )
        })?;
        let occupied = output
            .occupied_capacity(data_cap)
            .map_err(|err| {
                fail(
                    tx,
                    kind,
                    format!("output[{i}] occupied capacity overflow: {err}"),
                )
            })?
            .as_u64();
        if cap < occupied {
            return Err(fail(
                tx,
                kind,
                format!("output[{i}] capacity ({cap}) < occupied capacity ({occupied})"),
            ));
        }
    }
    Ok(())
}

fn verify_funding_spend_inputs(
    tx: &TransactionView,
    kind: CheckedTxKind,
) -> Result<(), TxInvariantViolation> {
    if tx.inputs().len() != 1 {
        return Err(fail(
            tx,
            kind,
            format!(
                "funding-lock spend must have exactly 1 input, got {}",
                tx.inputs().len()
            ),
        ));
    }
    let input0 = tx.inputs().get(0).expect("inputs.len() == 1");
    let out_index: u32 = input0.previous_output().index().unpack();
    if out_index != 0 {
        return Err(fail(
            tx,
            kind,
            format!("funding-lock input[0] previous_output index must be 0, got {out_index}"),
        ));
    }
    let since: u64 = input0.since().unpack();
    if since != 0 {
        return Err(fail(
            tx,
            kind,
            format!("funding-lock spend input[0] must not be timelocked (since={since})"),
        ));
    }
    Ok(())
}

fn verify_funding_spend_witness(
    tx: &TransactionView,
    kind: CheckedTxKind,
) -> Result<(), TxInvariantViolation> {
    #[cfg(test)]
    if tx.witnesses().is_empty() {
        return Ok(());
    }
    if tx.witnesses().len() != 1 {
        return Err(fail(
            tx,
            kind,
            format!(
                "funding-lock spend must have exactly 1 witness, got {}",
                tx.witnesses().len()
            ),
        ));
    }
    let raw = tx
        .witnesses()
        .get(0)
        .expect("witnesses.len() == 1")
        .raw_data();
    if raw.len() != FUNDING_LOCK_WITNESS_LEN || !raw.starts_with(&XUDT_COMPATIBLE_WITNESS) {
        return Err(fail(
            tx,
            kind,
            format!(
                "funding-lock witness[0] invalid length ({}) or missing XUDT_COMPATIBLE_WITNESS prefix",
                raw.len()
            ),
        ));
    }
    let pubkey_bytes = &raw[16..48];
    let sig_bytes = &raw[48..112];
    if pubkey_bytes == [0u8; 32] || sig_bytes == [0u8; 64] {
        return Err(fail(
            tx,
            kind,
            "funding-lock witness[0] contains zeroed pubkey or signature",
        ));
    }
    let xonly = XOnlyPublicKey::from_slice(pubkey_bytes).map_err(|err| {
        fail(
            tx,
            kind,
            format!("funding-lock witness[0] invalid x-only pubkey: {err}"),
        )
    })?;
    let sig = SchnorrSignature::from_slice(sig_bytes).map_err(|err| {
        fail(
            tx,
            kind,
            format!("funding-lock witness[0] invalid Schnorr signature: {err}"),
        )
    })?;
    let msg = compute_tx_message(tx);
    SECP256K1
        .verify_schnorr(&sig, &msg, &xonly)
        .map_err(|err| {
            fail(
                tx,
                kind,
                format!("funding-lock witness[0] Schnorr signature verification failed: {err}"),
            )
        })?;
    Ok(())
}

fn verify_asset_data_layout(
    tx: &TransactionView,
    kind: CheckedTxKind,
    output_index: usize,
    output: &CellOutput,
    data: &[u8],
) -> Result<(), TxInvariantViolation> {
    if output.type_().to_opt().is_some() {
        if data.len() < 16 {
            return Err(fail(
                tx,
                kind,
                format!(
                    "UDT output[{output_index}] data length ({}) < 16 bytes",
                    data.len()
                ),
            ));
        }
    } else if !data.is_empty() {
        return Err(fail(
            tx,
            kind,
            format!(
                "plain CKB output[{output_index}] unexpectedly has {} bytes of data",
                data.len()
            ),
        ));
    }
    Ok(())
}

fn parse_relative_delay_epoch(raw_delay: u64) -> Result<EpochNumberWithFraction, String> {
    let since = Since::from_raw_value(raw_delay);
    if !since.flags_is_valid() {
        return Err(format!(
            "delay_epoch (0x{raw_delay:016x}) has invalid reserved since flags"
        ));
    }
    if !since.is_relative() {
        return Err(format!("delay_epoch (0x{raw_delay:016x}) must be relative"));
    }
    match since.extract_metric() {
        Some((SinceType::EpochNumberWithFraction, full_value)) => {
            let epoch = EpochNumberWithFraction::from_full_value_unchecked(full_value);
            if epoch.length() == 0 || epoch.index() >= epoch.length() {
                return Err(format!(
                    "delay_epoch has invalid fraction {}/{}",
                    epoch.index(),
                    epoch.length()
                ));
            }
            Ok(epoch)
        }
        _ => Err(format!(
            "delay_epoch (0x{raw_delay:016x}) must use EpochNumberWithFraction"
        )),
    }
}

fn verify_valid_delay_epoch(
    tx: &TransactionView,
    kind: CheckedTxKind,
    raw_delay: u64,
) -> Result<EpochNumberWithFraction, TxInvariantViolation> {
    parse_relative_delay_epoch(raw_delay)
        .map_err(|reason| fail(tx, kind, format!("commitment {reason}")))
}

fn mul_epoch_fraction(
    delay: EpochNumberWithFraction,
    numerator: u64,
    denominator: u64,
) -> Option<EpochNumberWithFraction> {
    let delay_units = delay
        .number()
        .checked_mul(delay.length())?
        .checked_add(delay.index())?;
    let full_numerator = numerator.checked_mul(delay_units)?;
    let new_denominator = denominator.checked_mul(delay.length())?;
    if new_denominator == 0 {
        return None;
    }
    let new_integer = full_numerator / new_denominator;
    let new_numerator = full_numerator % new_denominator;
    let scale_factor = if new_denominator > 1800 {
        (new_denominator / 1800).checked_add(1)?
    } else {
        1
    };
    Some(EpochNumberWithFraction::new(
        new_integer,
        new_numerator / scale_factor,
        new_denominator / scale_factor,
    ))
}

fn absolute_expiry_secs(raw_since: u64) -> Option<u64> {
    let since = Since::from_raw_value(raw_since);
    if !since.flags_is_valid() || !since.is_absolute() {
        return None;
    }
    match since.extract_metric() {
        Some((SinceType::Timestamp, expiry_secs)) => Some(expiry_secs),
        _ => None,
    }
}

fn absolute_expiry_ms(raw_since: u64) -> Option<u64> {
    absolute_expiry_secs(raw_since)?.checked_mul(1000)
}

fn fail(
    tx: &TransactionView,
    kind: CheckedTxKind,
    reason: impl Into<String>,
) -> TxInvariantViolation {
    let violation = TxInvariantViolation {
        kind,
        tx_hash: tx.hash(),
        reason: reason.into(),
    };
    error!("{violation}");
    #[cfg(not(target_arch = "wasm32"))]
    if matches!(
        std::env::var("FIBER_STRICT_TX_INVARIANTS").as_deref(),
        Ok("1" | "true" | "TRUE")
    ) {
        panic!("{violation}");
    }
    violation
}
