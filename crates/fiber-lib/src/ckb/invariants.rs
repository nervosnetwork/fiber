//! Type-enforced pre-broadcast transaction invariant checks.
//!
//! [`CheckedTx`] wraps a [`TransactionView`] with private fields so that no caller outside this
//! module can construct one directly. Every transaction broadcast boundary in Fiber
//! (`CkbChainMessage::SendTx` and watchtower `send_checked_transaction`) requires a [`CheckedTx`],
//! ensuring that production, E2E, and unit-test transactions all pass through the same explicit
//! contract-invariant checks before leaving the node.

use std::collections::HashSet;

use ckb_sdk::{Since, SinceType};
use ckb_types::{
    core::{Capacity, TransactionView},
    packed::Byte32,
    prelude::*,
};
use fiber_types::{channel_v2_validation::XUDT_COMPATIBLE_WITNESS, ChannelFeatures};
use thiserror::Error;
use tracing::error;

#[cfg(test)]
mod tests;

/// Length of a revocation witness: 16B xUDT prefix + 1B marker (`0x00`) + 8B commitment number
/// + 32B x-only aggregated pubkey + 64B Schnorr signature.
const REVOCATION_WITNESS_LEN: usize = XUDT_COMPATIBLE_WITNESS.len() + 1 + 8 + 32 + 64;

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
pub struct SettlementTxInvariantContext<F> {
    /// Whether this settlement spends the remote party's commitment transaction.
    pub for_remote: bool,
    /// Current chain median time in milliseconds.
    pub current_time: u64,
    /// Number of tracked pending TLCs expected to match `witness[0]`.
    pub expected_pending_tlc_count: usize,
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
        Ok(Self {
            tx,
            kind: CheckedTxKind::Funding,
        })
    }

    /// Verifies invariants for a force-close commitment transaction.
    pub fn verify_commitment(tx: TransactionView) -> Result<Self, TxInvariantViolation> {
        verify_common_structure(&tx, CheckedTxKind::Commitment)?;
        let Some(output0) = tx.outputs().get(0) else {
            return Err(fail(
                &tx,
                CheckedTxKind::Commitment,
                "commitment tx missing output[0]",
            ));
        };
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
        Ok(Self {
            tx,
            kind: CheckedTxKind::Commitment,
        })
    }

    /// Verifies invariants for a cooperative shutdown transaction.
    pub fn verify_cooperative_close(tx: TransactionView) -> Result<Self, TxInvariantViolation> {
        verify_common_structure(&tx, CheckedTxKind::CooperativeClose)?;
        Ok(Self {
            tx,
            kind: CheckedTxKind::CooperativeClose,
        })
    }

    /// Verifies invariants for a watchtower revocation transaction.
    pub fn verify_revocation(tx: TransactionView) -> Result<Self, TxInvariantViolation> {
        verify_common_structure(&tx, CheckedTxKind::Revocation)?;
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
        Ok(Self {
            tx,
            kind: CheckedTxKind::Revocation,
        })
    }

    /// Verifies invariants for a watchtower settlement transaction (TLC or party balance unlock).
    ///
    /// Enforces the critical `commitment-lock` safety invariant: because unlocking a party balance
    /// slot (`0xFE`/`0xFF`) zeroes that party's 36-byte slot without checking
    /// `new_pending_htlc_count == 0`, settling our party balance while the counterparty's balance
    /// slot is non-zero immediately enables `two_parties_all_settled` for the counterparty to
    /// sweep all remaining pending HTLCs without preimage or expiry checks. Therefore, when our
    /// transaction unlocks our party balance while the counterparty's slot is non-zero, every
    /// remaining pending TLC not unlocked in this transaction must be an expired
    /// counterparty-owned TLC for which we hold no verified preimage.
    pub fn verify_settlement<F: Fn(usize) -> bool>(
        tx: TransactionView,
        ctx: SettlementTxInvariantContext<F>,
    ) -> Result<Self, TxInvariantViolation> {
        verify_common_structure(&tx, CheckedTxKind::Settlement)?;
        verify_settlement_witness_invariants(&tx, &ctx)?;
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

/// Verifies settlement witness and `two_parties_all_settled` safety invariants on an unsigned
/// external-signer settlement template before queueing it for signing.
///
/// Unlike [`CheckedTx::verify_settlement`], this allows sub-occupied payout capacities on unsigned
/// templates (e.g., a small CKB TLC waiting for the external wallet to attach a funding input).
pub fn verify_settlement_template<F: Fn(usize) -> bool>(
    tx: &TransactionView,
    ctx: &SettlementTxInvariantContext<F>,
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
    verify_settlement_witness_invariants(tx, ctx)
}

fn verify_settlement_witness_invariants<F: Fn(usize) -> bool>(
    tx: &TransactionView,
    ctx: &SettlementTxInvariantContext<F>,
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
        unlocks.push(unlock_type);
        cursor += entry_len;
    }

    if unlocks.is_empty() {
        return Err(fail(
            tx,
            CheckedTxKind::Settlement,
            "settlement tx witness[0] contains no unlocks",
        ));
    }

    let expected_party_unlock = if ctx.for_remote { 0xFFu8 } else { 0xFEu8 };
    let has_party_unlock = unlocks.contains(&expected_party_unlock);
    let counterparty_slot = if ctx.for_remote {
        remote_slot
    } else {
        local_slot
    };
    let counterparty_unsettled = counterparty_slot != [0u8; 36];

    if (!has_party_unlock || counterparty_unsettled) && tx.outputs().len() < 2 {
        return Err(fail(
            tx,
            CheckedTxKind::Settlement,
            "non-terminal settlement tx must include both successor commitment cell and payout output",
        ));
    }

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

        let unlocked_indices: HashSet<usize> = unlocks
            .iter()
            .copied()
            .filter(|&u| u < 0xFE)
            .map(usize::from)
            .collect();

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

fn absolute_expiry_ms(raw_since: u64) -> Option<u64> {
    let since = Since::from_raw_value(raw_since);
    if !since.is_absolute() {
        return None;
    }
    match since.extract_metric() {
        Some((SinceType::Timestamp, expiry_secs)) => expiry_secs.checked_mul(1000),
        _ => None,
    }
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
