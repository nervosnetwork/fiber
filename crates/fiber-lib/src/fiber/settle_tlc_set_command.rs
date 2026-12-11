use std::collections::HashSet;

use ckb_types::packed::Script;

use crate::{
    fiber::{
        channel::{
            is_received_tlc_claimable_offchain, ChannelActorState, ChannelActorStateStore,
            RemoveTlcCommand,
        },
        onchain_tlc_reconcile::{
            onchain_fulfilled_preimage, resolve_onchain_tlc, OnChainTlcResolution,
        },
        types::HoldTlc,
    },
    invoice::{CkbInvoice, CkbInvoiceStatus, InvoiceStore, PreimageStore},
    utils::payment::is_invoice_fulfilled,
};
use fiber_types::{
    AppliedFlags, ChannelState, CloseFlags, Hash256, HashAlgorithm, InboundTlcStatus,
    RemoveTlcFulfill, RemoveTlcReason, ShuttingDownFlags, TLCId, TlcErr, TlcErrPacket,
    TlcErrorCode, TlcInfo, TlcStatus,
};

/// Default Watchtower check interval in seconds (mirrors
/// `watchtower::actor::DEFAULT_WATCHTOWER_CHECK_INTERVAL_SECONDS`, available on wasm32 too).
pub(crate) const DEFAULT_WATCHTOWER_CHECK_INTERVAL_SECS: u64 = 60;

#[cfg(feature = "watchtower")]
const _: () = assert!(
    DEFAULT_WATCHTOWER_CHECK_INTERVAL_SECS
        == crate::watchtower::DEFAULT_WATCHTOWER_CHECK_INTERVAL_SECONDS
);

/// Base confirmation buffer (180s) for whole-second CKB median-time truncation (`tlc.expiry / 1000`),
/// tx construction/signing, and CKB block confirmation latency.
const ONCHAIN_TLC_BASE_CONFIRMATION_MARGIN_MS: u64 = 180_000;

/// Default safety margin (300s = 2x default Watchtower check interval + 180s base buffer) before
/// an unresolved force-closed on-chain TLC's expiry. Covers whole-second CKB median-time
/// truncation (`tlc.expiry / 1000`), a skipped Watchtower tick (`CreatePreimage` does not wake an
/// in-flight check), tx construction/signing, and CKB block confirmation latency without
/// subtracting the multi-hour `commitment_delay_epoch` on already-confirmed/matured or remote
/// commitments.
#[cfg(test)]
pub(crate) const ONCHAIN_TLC_CLAIM_SAFETY_MARGIN_MS: u64 =
    DEFAULT_WATCHTOWER_CHECK_INTERVAL_SECS * 2 * 1000 + ONCHAIN_TLC_BASE_CONFIRMATION_MARGIN_MS;

/// Compute the safety margin in milliseconds before an unresolved force-closed on-chain TLC's
/// expiry for a configured Watchtower check interval. Covers up to two polling intervals (in case
/// a check is already in-flight when `CreatePreimage` arrives) plus whole-second truncation, tx
/// construction/signing, and CKB block confirmation latency.
///
/// An interval of `0` disables periodic Watchtower checks, so it returns `u64::MAX` to treat
/// unresolved on-chain TLCs as unclaimable.
pub(crate) fn onchain_tlc_claim_safety_margin_ms(watchtower_check_interval_secs: u64) -> u64 {
    if watchtower_check_interval_secs == 0 {
        return u64::MAX;
    }
    watchtower_check_interval_secs
        .saturating_mul(2)
        .saturating_mul(1000)
        .saturating_add(ONCHAIN_TLC_BASE_CONFIRMATION_MARGIN_MS)
}

/// Single-source-of-truth claimability check for an unresolved received TLC on a force-closed
/// channel awaiting on-chain settlement. Compares whole seconds (`commitment-lock` truncates
/// `tlc.expiry` to seconds via `tlc.expiry / 1000`) with a non-zero safety margin derived from
/// `watchtower_check_interval_secs` before timeout.
pub(crate) fn is_unresolved_onchain_tlc_claimable_with_interval(
    tlc_expiry_ms: u64,
    now_ms: u64,
    watchtower_check_interval_secs: u64,
) -> bool {
    let safety_margin_ms = onchain_tlc_claim_safety_margin_ms(watchtower_check_interval_secs);
    let tlc_expiry_secs = tlc_expiry_ms / 1000;
    let cutoff_secs = now_ms.saturating_add(safety_margin_ms).div_ceil(1000);
    tlc_expiry_secs > cutoff_secs
}

/// Convenience wrapper using [`DEFAULT_WATCHTOWER_CHECK_INTERVAL_SECS`].
#[cfg(test)]
pub(crate) fn is_unresolved_onchain_tlc_claimable(tlc_expiry_ms: u64, now_ms: u64) -> bool {
    is_unresolved_onchain_tlc_claimable_with_interval(
        tlc_expiry_ms,
        now_ms,
        DEFAULT_WATCHTOWER_CHECK_INTERVAL_SECS,
    )
}

/// Runtime settlement context shared across invoice expiry reconciliation and
/// [`SettleTlcSetCommand`] so production callers cannot omit in-flight removals or the
/// configured Watchtower check interval.
#[derive(Debug, Clone)]
pub struct SettleTlcOptions {
    /// Received `(channel_id, tlc_id)` pairs with an in-flight `RemoveTlcFail` awaiting channel
    /// acknowledgement. Excluded from both live and external TLC accounting.
    pub in_flight_fails: HashSet<(Hash256, u64)>,
    /// Received `(channel_id, tlc_id)` pairs with an in-flight `RemoveTlcFulfill` awaiting channel
    /// acknowledgement. Omitted from candidate `self.tlcs` and counted as already fulfilling in
    /// external received TLC accounting so concurrent retries cannot over-fulfill an MPP invoice.
    pub in_flight_fulfills: HashSet<(Hash256, u64)>,
    /// Watchtower check interval in seconds used to compute on-chain TLC claimability margins.
    pub watchtower_check_interval_secs: u64,
}

#[cfg(test)]
impl Default for SettleTlcOptions {
    fn default() -> Self {
        Self {
            in_flight_fails: HashSet::new(),
            in_flight_fulfills: HashSet::new(),
            watchtower_check_interval_secs: DEFAULT_WATCHTOWER_CHECK_INTERVAL_SECS,
        }
    }
}

pub struct SettleTlcSetCommand<'s, S> {
    payment_hash: Hash256,
    is_hold_tlc_set: bool,
    allow_received_invoice: bool,
    excluded_tlcs: HashSet<(Hash256, u64)>,
    in_flight_fulfills: HashSet<(Hash256, u64)>,
    watchtower_check_interval_secs: u64,
    tlcs: Vec<TlcSettlementContext>,
    store: &'s S,
}

pub struct SettleOnChainFulfilledInvoiceCommand<'s, S> {
    payment_hash: Hash256,
    store: &'s S,
}

#[derive(Default)]
struct ExternalReceivedTlcs {
    count: usize,
    amount: u128,
    first_total_amount: Option<Option<u128>>,
    declared_total_amount: Option<u128>,
    has_inconsistent_total_amount: bool,
}

#[derive(Debug)]
pub struct TlcSettlementContext {
    channel_id: Hash256,
    id: u64,
    amount: u128,
    expiry: u64,
    total_amount: Option<u128>,
    shared_secret: [u8; 32],
    funding_udt_type_script: Option<Script>,
    hash_algorithm: HashAlgorithm,
}

impl TlcSettlementContext {
    pub fn new(
        tlc_info: &TlcInfo,
        channel_id: Hash256,
        funding_udt_type_script: Option<Script>,
    ) -> Self {
        Self {
            channel_id,
            id: tlc_info.id(),
            amount: tlc_info.amount,
            expiry: tlc_info.expiry,
            total_amount: tlc_info.total_amount,
            shared_secret: tlc_info.shared_secret,
            funding_udt_type_script,
            hash_algorithm: tlc_info.hash_algorithm,
        }
    }

    fn total_amount_or_amount(&self) -> u128 {
        self.total_amount.unwrap_or(self.amount)
    }

    fn into_remove_tlc_fail_settlement(self, error_code: TlcErrorCode) -> TlcSettlement {
        TlcSettlement::new(
            self.channel_id,
            RemoveTlcCommand {
                id: self.id,
                reason: RemoveTlcReason::RemoveTlcFail(TlcErrPacket::new(
                    TlcErr::new(error_code),
                    &self.shared_secret,
                )),
            },
        )
    }

    fn into_remove_tlc_fulfill_settlement(self, payment_preimage: Hash256) -> TlcSettlement {
        TlcSettlement::new(
            self.channel_id,
            RemoveTlcCommand {
                id: self.id,
                reason: RemoveTlcReason::RemoveTlcFulfill(RemoveTlcFulfill { payment_preimage }),
            },
        )
    }
}

impl<'s, S> SettleTlcSetCommand<'s, S>
where
    S: PreimageStore + InvoiceStore + ChannelActorStateStore,
{
    /// Construct an immediate (non-hold) settlement command with explicit runtime settlement
    /// options (in-flight removals and configured Watchtower check interval).
    pub fn new_immediate_tlc_set_with_options(
        payment_hash: Hash256,
        channel_tlc_ids: Vec<(Hash256, u64)>,
        store: &'s S,
        options: SettleTlcOptions,
    ) -> Self {
        let tlcs: Vec<_> = channel_tlc_ids
            .into_iter()
            .filter(|key| {
                !options.in_flight_fails.contains(key) && !options.in_flight_fulfills.contains(key)
            })
            .filter_map(|(channel_id, tlc_id)| make_sttlement_context(channel_id, tlc_id, store))
            .collect();
        Self {
            payment_hash,
            tlcs,
            store,
            is_hold_tlc_set: false,
            allow_received_invoice: false,
            excluded_tlcs: options.in_flight_fails,
            in_flight_fulfills: options.in_flight_fulfills,
            watchtower_check_interval_secs: options.watchtower_check_interval_secs,
        }
    }

    /// Construct a hold-TLC settlement command with explicit runtime settlement options
    /// (in-flight removals and configured Watchtower check interval).
    pub fn new_hold_tlc_set_with_options(
        payment_hash: Hash256,
        store: &'s S,
        allow_received_invoice: bool,
        options: SettleTlcOptions,
    ) -> Self {
        let tlcs = store
            .get_payment_hold_tlcs(payment_hash)
            .iter()
            .filter(|hold_tlc| {
                let key = (hold_tlc.channel_id, hold_tlc.tlc_id);
                !options.in_flight_fails.contains(&key)
                    && !options.in_flight_fulfills.contains(&key)
            })
            .filter_map(|hold_tlc| {
                make_sttlement_context(hold_tlc.channel_id, hold_tlc.tlc_id, store)
            })
            .collect();

        Self {
            payment_hash,
            tlcs,
            store,
            is_hold_tlc_set: true,
            allow_received_invoice,
            excluded_tlcs: options.in_flight_fails,
            in_flight_fulfills: options.in_flight_fulfills,
            watchtower_check_interval_secs: options.watchtower_check_interval_secs,
        }
    }

    #[cfg(test)]
    pub fn new(payment_hash: Hash256, channel_tlc_ids: Vec<(Hash256, u64)>, store: &'s S) -> Self {
        if channel_tlc_ids.is_empty() {
            Self::new_hold_tlc_set(payment_hash, store)
        } else {
            Self::new_immediate_tlc_set(payment_hash, channel_tlc_ids, store)
        }
    }

    #[cfg(test)]
    pub fn new_immediate_tlc_set(
        payment_hash: Hash256,
        channel_tlc_ids: Vec<(Hash256, u64)>,
        store: &'s S,
    ) -> Self {
        Self::new_immediate_tlc_set_with_options(
            payment_hash,
            channel_tlc_ids,
            store,
            SettleTlcOptions::default(),
        )
    }

    #[cfg(test)]
    pub fn new_hold_tlc_set(payment_hash: Hash256, store: &'s S) -> Self {
        Self::new_hold_tlc_set_with_options(payment_hash, store, false, SettleTlcOptions::default())
    }

    #[cfg(test)]
    pub fn new_hold_tlc_set_excluding(
        payment_hash: Hash256,
        store: &'s S,
        allow_received_invoice: bool,
        excluded_tlcs: &HashSet<(Hash256, u64)>,
    ) -> Self {
        Self::new_hold_tlc_set_with_options(
            payment_hash,
            store,
            allow_received_invoice,
            SettleTlcOptions {
                in_flight_fails: excluded_tlcs.clone(),
                ..SettleTlcOptions::default()
            },
        )
    }

    #[cfg(test)]
    pub fn new_received_hold_tlc_set(payment_hash: Hash256, store: &'s S) -> Self {
        Self::new_hold_tlc_set_with_options(payment_hash, store, true, SettleTlcOptions::default())
    }

    /// Override the Watchtower check interval used to compute on-chain TLC claimability margins.
    #[cfg(test)]
    pub fn with_watchtower_check_interval_secs(
        mut self,
        watchtower_check_interval_secs: u64,
    ) -> Self {
        self.watchtower_check_interval_secs = watchtower_check_interval_secs;
        self
    }

    /// Account for `(channel_id, tlc_id)` pairs that already have an in-flight `RemoveTlcFulfill`
    /// awaiting channel acknowledgement.
    #[cfg(test)]
    pub fn with_in_flight_fulfills(mut self, in_flight_fulfills: &HashSet<(Hash256, u64)>) -> Self {
        if !in_flight_fulfills.is_empty() {
            self.tlcs
                .retain(|tlc| !in_flight_fulfills.contains(&(tlc.channel_id, tlc.id)));
            self.in_flight_fulfills
                .extend(in_flight_fulfills.iter().copied());
        }
        self
    }

    pub fn run(mut self) -> Vec<TlcSettlement> {
        let (Some(invoice), Some(invoice_status)) = (
            self.store.get_invoice(&self.payment_hash),
            self.store.get_invoice_status(&self.payment_hash),
        ) else {
            // TLC without invoice should not be settled via SettleTlcSetCommand, reject them as invoice
            // canceled.
            return self.reject_all(TlcErrorCode::InvoiceCancelled);
        };

        if let Err(error_code) = self.verify(&invoice, &invoice_status) {
            return self.reject_all(error_code);
        }

        if self.should_skip_received_hold_set(&invoice_status) {
            return self.skip_all();
        }

        // For immediate single-path invoices, persist the selected `(channel_id, tlc_id)` in
        // `payment_hold_tlcs` before transitioning the invoice from `Open` to `Received`.
        // If a crash occurred between persisting that selection and marking the invoice `Received`,
        // only the already-selected live TLC may proceed; competing TLCs are rejected.
        let mut persisted_single_path_holds = Vec::new();
        let mut pre_rejected = Vec::new();
        if !self.is_hold_tlc_set && !invoice.allow_mpp() && invoice_status == CkbInvoiceStatus::Open
        {
            persisted_single_path_holds = self
                .store
                .get_payment_hold_tlcs(self.payment_hash)
                .into_iter()
                .filter(|hold| {
                    make_sttlement_context(hold.channel_id, hold.tlc_id, self.store).is_some()
                })
                .collect();
            if !persisted_single_path_holds.is_empty() {
                let mut kept = Vec::new();
                let mut disallowed = Vec::new();
                for tlc in std::mem::take(&mut self.tlcs) {
                    if persisted_single_path_holds
                        .iter()
                        .any(|hold| hold.channel_id == tlc.channel_id && hold.tlc_id == tlc.id)
                    {
                        kept.push(tlc);
                    } else {
                        disallowed.push(tlc);
                    }
                }
                self.tlcs = kept;
                pre_rejected = self.reject_tlcs(disallowed, TlcErrorCode::HoldTlcTimeout);
                if self.tlcs.is_empty() {
                    return pre_rejected;
                }
            }
        }

        // For an already-Received invoice with a known preimage (e.g. crash recovery or retry
        // after some MPP parts were already fulfilled and removed from payment_hold_tlcs), account
        // for any TLCs already fulfilling on channels. Also account for committed received TLCs on
        // force-closed channels awaiting on-chain settlement (which watchtower can claim with the
        // preimage without emitting off-chain RemoveTlc commands to the closed channel) so open
        // parts are settled when the total is met and overpaid open parts are still rejected.
        let include_already_fulfilled = self.allow_received_invoice
            && invoice_status == CkbInvoiceStatus::Received
            && self.store.get_preimage(&self.payment_hash).is_some();
        if include_already_fulfilled && self.tlcs.is_empty() {
            return Vec::new();
        }
        let external = self.counted_external_received_tlcs(&invoice, include_already_fulfilled);
        if invoice.allow_mpp() && external.count > 0 && !self.tlcs.is_empty() {
            let live_total_amount = self.tlcs[0].total_amount;
            if external.has_inconsistent_total_amount
                || external.first_total_amount != Some(live_total_amount)
            {
                let mut rejected = self.reject_all(TlcErrorCode::IncorrectOrUnknownPaymentDetails);
                rejected.extend(pre_rejected);
                return rejected;
            }
        }
        let mut rejected = self.leave_just_fulfilled_tlcs_with_already_fulfilled(
            &invoice,
            external.count,
            external.amount,
        );
        rejected.extend(pre_rejected);
        if self.tlcs.is_empty() {
            // If all remaining claimable parts of a complete manual invoice live on force-closed
            // channels awaiting on-chain settlement, still transition `Open -> Received` so the
            // operator can call `settle_invoice` and reveal the preimage to the watchtower.
            let onchain_complete = if invoice.allow_mpp() {
                if external.count > 0 && !external.has_inconsistent_total_amount {
                    if let Some(declared_total_amount) = external.declared_total_amount {
                        let required_total = invoice.amount.unwrap_or(declared_total_amount);
                        required_total > 0
                            && declared_total_amount >= invoice.amount.unwrap_or_default()
                            && external.amount >= required_total
                    } else {
                        false
                    }
                } else {
                    false
                }
            } else {
                external.count >= 1
            };
            if onchain_complete {
                self.mark_invoice_as_received_if_still_open(&invoice_status);
            }
            return rejected;
        }

        // Persist the selected TLC for immediate single-path invoices before marking the invoice
        // `Received` so crash recovery via `SettleReceivedHoldTlcSet` can only ever recover this
        // exact selection, while any competing TLC arriving after `Received` is always rejected.
        if !self.is_hold_tlc_set && !invoice.allow_mpp() && invoice_status == CkbInvoiceStatus::Open
        {
            for tlc in &self.tlcs {
                if !persisted_single_path_holds
                    .iter()
                    .any(|hold| hold.channel_id == tlc.channel_id && hold.tlc_id == tlc.id)
                {
                    self.store.insert_payment_hold_tlc(
                        self.payment_hash,
                        HoldTlc {
                            channel_id: tlc.channel_id,
                            tlc_id: tlc.id,
                            hold_expire_at: tlc.expiry,
                        },
                    );
                }
            }
        }

        // Now we are sure the invoice is fulfilled, and `self.tlcs` is ready to be settled.
        // Update invoice status to Received
        self.mark_invoice_as_received_if_still_open(&invoice_status);

        let mut settlements = self.try_settle_all();
        settlements.append(&mut rejected);
        settlements
    }

    /// Count received non-forwarding TLCs for `self.payment_hash` that are not in `self.tlcs`
    /// and either:
    /// - have already entered fulfillment (`removed_reason` or queued `RemoveTlcFulfill`) when
    ///   `include_already_fulfilled` is true, or
    /// - sit on a force-closed channel awaiting on-chain settlement (committed and not failed),
    ///   so the watchtower will claim them on-chain once the preimage is available.
    fn counted_external_received_tlcs(
        &self,
        invoice: &CkbInvoice,
        include_already_fulfilled: bool,
    ) -> ExternalReceivedTlcs {
        let in_current_set: HashSet<(Hash256, u64)> = self
            .tlcs
            .iter()
            .map(|tlc| (tlc.channel_id, tlc.id))
            .collect();
        let now = crate::now_timestamp_as_millis_u64();
        let required_amount = invoice.amount.unwrap_or_default();
        let mut external = ExternalReceivedTlcs::default();
        for channel_id in self
            .store
            .get_channel_ids_by_payment_hash(&self.payment_hash)
        {
            let Some(state) = self.store.get_channel_actor_state(&channel_id) else {
                continue;
            };
            if state.ensure_v2_not_quarantined().is_err() {
                continue;
            }
            let awaiting_onchain = is_closed_awaiting_onchain_settlement(&state);
            for tlc in &state.core.tlc_state.received_tlcs.tlcs {
                if tlc.payment_hash != self.payment_hash
                    || tlc.forwarding_tlc.is_some()
                    || state.is_waiting_forward_result_for_received_tlc(tlc.tlc_id)
                    || in_current_set.contains(&(channel_id, tlc.id()))
                    || self.excluded_tlcs.contains(&(channel_id, tlc.id()))
                    || is_tlc_failed_or_queued_fail(&state, tlc)
                    || !is_tlc_eligible_for_invoice(&state, tlc, invoice)
                {
                    continue;
                }
                let is_fulfilling = include_already_fulfilled
                    && (is_tlc_fulfilling(&state, tlc)
                        || self.in_flight_fulfills.contains(&(channel_id, tlc.id())));
                let is_closed_claimable = if awaiting_onchain
                    && matches!(
                        tlc.status,
                        TlcStatus::Inbound(
                            InboundTlcStatus::Committed | InboundTlcStatus::LocalRemoved
                        )
                    )
                    && (invoice.allow_mpp() || tlc.amount >= required_amount)
                {
                    match resolve_onchain_tlc(
                        &channel_id,
                        self.store,
                        tlc.tlc_id,
                        tlc.payment_hash,
                        tlc.hash_algorithm,
                    ) {
                        OnChainTlcResolution::Fulfilled(_) => true,
                        OnChainTlcResolution::Unknown => {
                            is_unresolved_onchain_tlc_claimable_with_interval(
                                tlc.expiry,
                                now,
                                self.watchtower_check_interval_secs,
                            )
                        }
                        OnChainTlcResolution::SettledWithoutPreimage
                        | OnChainTlcResolution::SettledWithInvalidPreimage => false,
                    }
                } else {
                    false
                };
                if is_fulfilling || is_closed_claimable {
                    external.count += 1;
                    external.amount = external.amount.saturating_add(tlc.amount);
                    match external.first_total_amount {
                        None => {
                            external.first_total_amount = Some(tlc.total_amount);
                            external.declared_total_amount =
                                Some(tlc.total_amount.unwrap_or(tlc.amount));
                        }
                        Some(first_total_amount) => {
                            if tlc.total_amount != first_total_amount {
                                external.has_inconsistent_total_amount = true;
                            }
                        }
                    }
                }
            }
        }
        external
    }

    /// Leave just fulfilled tlcs, and reject the rest.
    ///
    /// Return settlements for rejected tlcs.
    ///
    /// When the invoice is not fulfilled:
    /// - If invoice allows mpp, clear tlcs and return empty settlements,
    /// - Otherwise, reject all tlcs and return settlements for rejected tlcs.
    ///
    /// When this function returns, and `self.tlcs` is not empty, it means the
    /// invoice is now fulfilled, and `self.tlcs` is ready to be settled.
    fn leave_just_fulfilled_tlcs_with_already_fulfilled(
        &mut self,
        invoice: &CkbInvoice,
        already_fulfilled_count: usize,
        already_fulfilled_amount: u128,
    ) -> Vec<TlcSettlement> {
        if invoice.allow_mpp() {
            self.leave_just_fulfilled_tlcs_for_mpp_invoice(invoice, already_fulfilled_amount)
        } else {
            self.leave_just_fulfilled_tlcs_for_non_mpp_invoice(invoice, already_fulfilled_count)
        }
    }

    fn leave_just_fulfilled_tlcs_for_mpp_invoice(
        &mut self,
        invoice: &CkbInvoice,
        already_fulfilled_amount: u128,
    ) -> Vec<TlcSettlement> {
        let Some(first_tlc) = self.tlcs.first() else {
            return Vec::new();
        };

        let declared_total_amount = first_tlc.total_amount_or_amount();
        if declared_total_amount < invoice.amount.unwrap_or_default() {
            return self.reject_all(TlcErrorCode::IncorrectOrUnknownPaymentDetails);
        }
        // The invoice amount is authoritative when present. A payer-declared total
        // that exceeds it must not be able to block settlement, including for TLCs
        // persisted before acceptance-time validation was added.
        let total_amount = invoice.amount.unwrap_or(declared_total_amount);
        if total_amount == 0 {
            return self.reject_all(TlcErrorCode::IncorrectOrUnknownPaymentDetails);
        }

        let mut accumulated_amount = already_fulfilled_amount;
        // Remove overpaid TLCs
        let mut retain_len: usize = 0;
        for tlc in self.tlcs.iter() {
            if accumulated_amount < total_amount {
                accumulated_amount = accumulated_amount.saturating_add(tlc.amount);
                retain_len += 1;
            }
        }

        // If not fulfilled, clear tlcs and return empty settlements.
        if accumulated_amount < total_amount {
            self.tlcs.clear();
            Vec::new()
        } else {
            let overpaid_tlcs = self.tlcs.split_off(retain_len);
            self.reject_tlcs(overpaid_tlcs, TlcErrorCode::HoldTlcTimeout)
        }
    }

    fn leave_just_fulfilled_tlcs_for_non_mpp_invoice(
        &mut self,
        invoice: &CkbInvoice,
        already_fulfilled_count: usize,
    ) -> Vec<TlcSettlement> {
        if already_fulfilled_count > 0 {
            return self.reject_all(TlcErrorCode::HoldTlcTimeout);
        }
        let required_amount = invoice.amount.unwrap_or_default();

        let Some(index) = self
            .tlcs
            .iter()
            .position(|tlc| tlc.amount >= required_amount)
        else {
            // No one fulfilled, reject all
            return self.reject_all(TlcErrorCode::IncorrectOrUnknownPaymentDetails);
        };

        let mut rejected_tlcs = std::mem::take(&mut self.tlcs);
        self.tlcs.push(rejected_tlcs.swap_remove(index));
        self.reject_tlcs(rejected_tlcs, TlcErrorCode::HoldTlcTimeout)
    }

    /// Verify TLCs against the invoice.
    ///
    /// Returns `Err` to reject all tlcs with the error code.
    fn verify(
        &self,
        invoice: &CkbInvoice,
        invoice_status: &CkbInvoiceStatus,
    ) -> Result<(), TlcErrorCode> {
        self.verify_invoice_status(invoice, invoice_status)?;
        self.verify_tlc_asset_and_hash_algorithm(invoice)?;
        self.verify_mpp_tlcs_have_consistent_total_amount(invoice)?;
        Ok(())
    }

    fn verify_tlc_asset_and_hash_algorithm(
        &self,
        invoice: &CkbInvoice,
    ) -> Result<(), TlcErrorCode> {
        let expected_hash_algorithm = invoice.hash_algorithm().copied().unwrap_or_default();
        if self.tlcs.iter().any(|tlc| {
            tlc.funding_udt_type_script.as_ref() != invoice.udt_type_script()
                || tlc.hash_algorithm != expected_hash_algorithm
        }) {
            tracing::error!(
                "TLCs do not match invoice asset or hash algorithm for payment hash {}",
                self.payment_hash
            );
            return Err(TlcErrorCode::IncorrectOrUnknownPaymentDetails);
        }
        Ok(())
    }

    fn verify_invoice_status(
        &self,
        invoice: &CkbInvoice,
        invoice_status: &CkbInvoiceStatus,
    ) -> Result<(), TlcErrorCode> {
        match invoice_status {
            CkbInvoiceStatus::Open => {
                // Check if Open invoice is expired by its expiry field.
                if invoice.is_expired() {
                    Err(TlcErrorCode::InvoiceExpired)
                } else {
                    Ok(())
                }
            }
            CkbInvoiceStatus::Received => {
                if self.is_hold_tlc_set || self.allow_received_invoice {
                    Ok(())
                } else {
                    Err(TlcErrorCode::HoldTlcTimeout)
                }
            }
            CkbInvoiceStatus::Expired => Err(TlcErrorCode::InvoiceExpired),
            CkbInvoiceStatus::Cancelled => Err(TlcErrorCode::InvoiceCancelled),
            CkbInvoiceStatus::Paid => Err(TlcErrorCode::HoldTlcTimeout),
        }
    }

    fn should_skip_received_hold_set(&self, invoice_status: &CkbInvoiceStatus) -> bool {
        // Multiple channel actors can enqueue SettleHoldTlcSet for the same MPP hold invoice.
        // Once one command marks the invoice Received, later stale commands must not reject the
        // already-held TLCs. Preimage reveal uses the explicit received-hold path below.
        *invoice_status == CkbInvoiceStatus::Received
            && self.is_hold_tlc_set
            && !self.allow_received_invoice
    }

    fn verify_mpp_tlcs_have_consistent_total_amount(
        &self,
        invoice: &CkbInvoice,
    ) -> Result<(), TlcErrorCode> {
        if invoice.allow_mpp()
            && self.tlcs.len() > 1
            && !self
                .tlcs
                .windows(2)
                .all(|w| w[0].total_amount == w[1].total_amount)
        {
            tracing::error!("TLCs have inconsistent total_amount");
            return Err(TlcErrorCode::IncorrectOrUnknownPaymentDetails);
        }
        Ok(())
    }

    fn try_settle_all(self) -> Vec<TlcSettlement> {
        if let Some(payment_preimage) = self.store.get_preimage(&self.payment_hash) {
            self.tlcs
                .into_iter()
                .map(|tlc| tlc.into_remove_tlc_fulfill_settlement(payment_preimage))
                .collect()
        } else {
            // Skip this time and retry later when the preimage is available.
            self.skip_all()
        }
    }

    fn reject_tlcs(
        &self,
        tlcs: Vec<TlcSettlementContext>,
        error_code: TlcErrorCode,
    ) -> Vec<TlcSettlement> {
        if tlcs.is_empty() {
            return Vec::new();
        }
        tracing::error!(
            "Remove TLCs for payment hash {} because of error {:?}",
            self.payment_hash,
            error_code,
        );
        tracing::debug!(
            "Removed TLCs for payment hash {} because of error {:?}: {:?}",
            self.payment_hash,
            error_code,
            tlcs,
        );
        tlcs.into_iter()
            .map(|tlc| tlc.into_remove_tlc_fail_settlement(error_code))
            .collect()
    }

    fn reject_all(&mut self, error_code: TlcErrorCode) -> Vec<TlcSettlement> {
        let tlcs = std::mem::take(&mut self.tlcs);
        self.reject_tlcs(tlcs, error_code)
    }

    fn skip_all(self) -> Vec<TlcSettlement> {
        Vec::new()
    }

    fn mark_invoice_as_received_if_still_open(&self, invoice_status: &CkbInvoiceStatus) {
        if *invoice_status == CkbInvoiceStatus::Open {
            self.store
                .update_invoice_status(&self.payment_hash, CkbInvoiceStatus::Received)
                .expect("update invoice status failed");
        }
    }
}

impl<'s, S> SettleOnChainFulfilledInvoiceCommand<'s, S>
where
    S: InvoiceStore + ChannelActorStateStore,
{
    pub fn new(payment_hash: Hash256, store: &'s S) -> Self {
        Self {
            payment_hash,
            store,
        }
    }

    pub fn run(self) -> bool {
        let Some(invoice) = self.store.get_invoice(&self.payment_hash) else {
            return false;
        };
        if self.store.get_invoice_status(&self.payment_hash) == Some(CkbInvoiceStatus::Paid) {
            return false;
        }

        let fulfilled_received_tlcs =
            collect_onchain_fulfilled_received_tlcs(self.store, self.payment_hash, &invoice);
        if invoice.allow_mpp()
            && fulfilled_received_tlcs.len() > 1
            && !fulfilled_received_tlcs
                .windows(2)
                .all(|w| w[0].total_amount == w[1].total_amount)
        {
            tracing::error!(
                "On-chain fulfilled TLCs have inconsistent total_amount for payment hash {}",
                self.payment_hash
            );
            return false;
        }

        if is_invoice_fulfilled(&invoice, fulfilled_received_tlcs.iter()) {
            self.store
                .update_invoice_status(&self.payment_hash, CkbInvoiceStatus::Paid)
                .expect("update invoice status failed");
            true
        } else {
            false
        }
    }
}

/// Reconcile a `Received` manual hold invoice (with no revealed preimage yet) after one of its
/// received TLCs is removed due to timeout/failure (on-chain or off-chain).
///
/// `CkbInvoiceStatus` is strictly monotonic (`Open -> Received -> Expired | Cancelled | Paid`),
/// so once the remaining claimable TLCs can no longer fulfill the invoice's full amount, the
/// status advances to `Expired` rather than reverting to `Open` (new inbound TLCs are rejected
/// once status != `Open`, so an underfunded partial MPP set cannot be topped up). Returns `true`
/// if transitioned.
#[cfg(test)]
pub fn expire_received_invoice_if_unfulfillable<S>(store: &S, payment_hash: Hash256) -> bool
where
    S: InvoiceStore + PreimageStore + ChannelActorStateStore,
{
    expire_received_invoice_if_unfulfillable_with_options(
        store,
        payment_hash,
        &SettleTlcOptions::default(),
    )
}

/// Variant of [`expire_received_invoice_if_unfulfillable`] that accepts explicit runtime
/// [`SettleTlcOptions`] (excluding in-flight failed TLCs awaiting channel acknowledgement and
/// honoring the configured Watchtower check interval for force-closed on-chain TLC claimability).
pub fn expire_received_invoice_if_unfulfillable_with_options<S>(
    store: &S,
    payment_hash: Hash256,
    options: &SettleTlcOptions,
) -> bool
where
    S: InvoiceStore + PreimageStore + ChannelActorStateStore,
{
    if store.get_invoice_status(&payment_hash) != Some(CkbInvoiceStatus::Received)
        || store.get_preimage(&payment_hash).is_some()
    {
        return false;
    }
    let Some(invoice) = store.get_invoice(&payment_hash) else {
        return false;
    };
    let now = crate::now_timestamp_as_millis_u64();
    let mut seen = HashSet::new();
    let mut claimable_tlcs: Vec<(u128, Option<u128>)> = Vec::new();
    // Track total_amount consistency across ALL non-excluded live holds (including ones inside
    // the off-chain expiry window) using the same live-TLC eligibility filter as
    // `SettleTlcSetCommand::verify` (`make_sttlement_context`).
    let mut first_live_total: Option<Option<u128>> = None;
    let mut has_inconsistent_live_total = false;

    for hold in store.get_payment_hold_tlcs(payment_hash) {
        if options
            .in_flight_fails
            .contains(&(hold.channel_id, hold.tlc_id))
        {
            continue;
        }
        let Some(state) = store.get_channel_actor_state(&hold.channel_id) else {
            continue;
        };
        let Some(tlc) = get_live_received_tlc_for_settlement(&state, hold.tlc_id) else {
            continue;
        };
        if !tlc_matches_invoice_asset_and_hash(&state, tlc, &invoice) {
            continue;
        }
        match first_live_total {
            None => first_live_total = Some(tlc.total_amount),
            Some(first) if first != tlc.total_amount => has_inconsistent_live_total = true,
            Some(_) => {}
        }
        if is_received_tlc_claimable_offchain(state.commitment_delay_epoch, tlc.expiry, now)
            && seen.insert((hold.channel_id, tlc.tlc_id))
        {
            claimable_tlcs.push((tlc.amount, tlc.total_amount));
        }
    }

    for channel_id in store.get_channel_ids_by_payment_hash(&payment_hash) {
        let Some(state) = store.get_channel_actor_state(&channel_id) else {
            continue;
        };
        if !is_closed_awaiting_onchain_settlement(&state) {
            continue;
        }
        for tlc in &state.core.tlc_state.received_tlcs.tlcs {
            if tlc.payment_hash != payment_hash
                || tlc.forwarding_tlc.is_some()
                || state.is_waiting_forward_result_for_received_tlc(tlc.tlc_id)
                || options.in_flight_fails.contains(&(channel_id, tlc.id()))
                || is_tlc_failed_or_queued_fail(&state, tlc)
                || !is_tlc_eligible_for_invoice(&state, tlc, &invoice)
                || !matches!(
                    tlc.status,
                    TlcStatus::Inbound(
                        InboundTlcStatus::Committed | InboundTlcStatus::LocalRemoved
                    )
                )
            {
                continue;
            }
            match resolve_onchain_tlc(
                &channel_id,
                store,
                tlc.tlc_id,
                tlc.payment_hash,
                tlc.hash_algorithm,
            ) {
                OnChainTlcResolution::Fulfilled(_) => return false,
                OnChainTlcResolution::Unknown
                    if is_unresolved_onchain_tlc_claimable_with_interval(
                        tlc.expiry,
                        now,
                        options.watchtower_check_interval_secs,
                    ) =>
                {
                    if seen.insert((channel_id, tlc.tlc_id)) {
                        claimable_tlcs.push((tlc.amount, tlc.total_amount));
                    }
                }
                OnChainTlcResolution::Unknown
                | OnChainTlcResolution::SettledWithoutPreimage
                | OnChainTlcResolution::SettledWithInvalidPreimage => {}
            }
        }
    }

    let still_fulfillable = if invoice.allow_mpp() {
        // Match `SettleTlcSetCommand`'s MPP consistency & non-zero amount checks so
        // `settle_invoice` never discloses a preimage for a set that `SettleReceivedHoldTlcSet`
        // will immediately reject.
        if let Some((first_amt, first_total)) = claimable_tlcs.first().copied() {
            let consistent_total = !has_inconsistent_live_total
                && claimable_tlcs
                    .iter()
                    .all(|(_, total)| *total == first_total);
            let declared_total = first_total.unwrap_or(first_amt);
            let required_total = invoice.amount().unwrap_or(declared_total);
            let sum = claimable_tlcs
                .iter()
                .fold(0u128, |acc, (amt, _)| acc.saturating_add(*amt));
            consistent_total
                && required_total > 0
                && declared_total >= invoice.amount().unwrap_or_default()
                && sum >= required_total
        } else {
            false
        }
    } else {
        let required_amount = invoice.amount().unwrap_or(1);
        required_amount > 0
            && claimable_tlcs
                .iter()
                .any(|(amt, _)| *amt >= required_amount)
    };
    if still_fulfillable {
        return false;
    }

    match store.expire_received_invoice_if_unsettled(&payment_hash) {
        Ok(expired) => expired,
        Err(err) => {
            tracing::error!(
                "Failed to expire Received invoice {payment_hash} after TLC timeout/removal: {err}"
            );
            false
        }
    }
}

/// Reconcile all `Received` invoices without a preimage by expiring any that no longer have
/// claimable received TLCs. Returns the payment hashes that transitioned to `Expired`.
#[cfg(test)]
pub fn reconcile_received_invoices_expiry<S>(store: &S) -> Vec<Hash256>
where
    S: InvoiceStore + PreimageStore + ChannelActorStateStore,
{
    reconcile_received_invoices_expiry_with_options(store, &SettleTlcOptions::default())
}

/// Variant of [`reconcile_received_invoices_expiry`] that accepts explicit runtime
/// [`SettleTlcOptions`].
pub fn reconcile_received_invoices_expiry_with_options<S>(
    store: &S,
    options: &SettleTlcOptions,
) -> Vec<Hash256>
where
    S: InvoiceStore + PreimageStore + ChannelActorStateStore,
{
    let mut expired = Vec::new();
    for payment_hash in store.list_received_invoice_hashes() {
        if store.get_preimage(&payment_hash).is_none()
            && expire_received_invoice_if_unfulfillable_with_options(store, payment_hash, options)
        {
            expired.push(payment_hash);
        }
    }
    expired
}

fn collect_onchain_fulfilled_received_tlcs(
    store: &impl ChannelActorStateStore,
    payment_hash: Hash256,
    invoice: &CkbInvoice,
) -> Vec<TlcInfo> {
    store
        .get_channel_ids_by_payment_hash(&payment_hash)
        .into_iter()
        .filter_map(|channel_id| store.get_channel_actor_state(&channel_id))
        .flat_map(|state| {
            let channel_id = state.get_id();
            let eligible_tlcs: Vec<TlcInfo> = state
                .core
                .tlc_state
                .received_tlcs
                .tlcs
                .iter()
                .filter(|tlc| {
                    tlc.forwarding_tlc.is_none()
                        && !state.is_waiting_forward_result_for_received_tlc(tlc.tlc_id)
                        && if invoice.allow_mpp() {
                            // MPP fulfillment depends on onion-peeled `total_amount` /
                            // `payment_secret`, which are only populated once `AppliedFlags::ADD`
                            // has been applied.
                            is_tlc_eligible_for_invoice(&state, tlc, invoice)
                        } else {
                            // Single-path invoices may reconcile `AnnounceWaitPrevAck` /
                            // `AnnounceWaitAck` on-chain fulfillments before `AppliedFlags::ADD`.
                            tlc_matches_invoice_asset_and_hash(&state, tlc, invoice)
                        }
                })
                .cloned()
                .collect();
            eligible_tlcs.into_iter().map(move |tlc| (channel_id, tlc))
        })
        .filter_map(|(channel_id, tlc)| {
            if tlc.payment_hash != payment_hash {
                return None;
            }
            let Some(RemoveTlcReason::RemoveTlcFulfill(fulfill)) = &tlc.removed_reason else {
                return None;
            };
            let preimage = onchain_fulfilled_preimage(&channel_id, store, &tlc)?;
            (preimage == fulfill.payment_preimage).then_some(tlc)
        })
        .collect()
}

/// Check that a received TLC matches the invoice's asset (UDT type script) and hash algorithm.
/// Used by on-chain fulfillment reconciliation (which may reconcile `AnnounceWaitPrevAck` /
/// `AnnounceWaitAck` TLCs before `AppliedFlags::ADD` is set off-chain).
pub(crate) fn tlc_matches_invoice_asset_and_hash(
    state: &ChannelActorState,
    tlc: &TlcInfo,
    invoice: &CkbInvoice,
) -> bool {
    state.funding_udt_type_script.as_ref() == invoice.udt_type_script()
        && tlc.hash_algorithm == invoice.hash_algorithm().copied().unwrap_or_default()
}

pub(crate) fn is_tlc_eligible_for_invoice(
    state: &ChannelActorState,
    tlc: &TlcInfo,
    invoice: &CkbInvoice,
) -> bool {
    tlc.applied_flags.contains(AppliedFlags::ADD)
        && tlc_matches_invoice_asset_and_hash(state, tlc, invoice)
}

fn is_tlc_failed_or_queued_fail(state: &ChannelActorState, tlc: &TlcInfo) -> bool {
    matches!(tlc.removed_reason, Some(RemoveTlcReason::RemoveTlcFail(_)))
        || state.retryable_tlc_operations.iter().any(|op| {
            matches!(
                op,
                fiber_types::RetryableTlcOperation::RemoveTlc(
                    queued,
                    RemoveTlcReason::RemoveTlcFail(_)
                ) if *queued == tlc.tlc_id
            )
        })
}

fn is_tlc_fulfilling(state: &ChannelActorState, tlc: &TlcInfo) -> bool {
    matches!(
        tlc.removed_reason,
        Some(RemoveTlcReason::RemoveTlcFulfill(_))
    ) || state.retryable_tlc_operations.iter().any(|op| {
        matches!(
            op,
            fiber_types::RetryableTlcOperation::RemoveTlc(
                queued,
                RemoveTlcReason::RemoveTlcFulfill(_)
            ) if *queued == tlc.tlc_id
        )
    })
}

fn is_closed_awaiting_onchain_settlement(state: &ChannelActorState) -> bool {
    match state.state {
        ChannelState::Closed(flags) => flags.contains(CloseFlags::WAITING_ONCHAIN_SETTLEMENT),
        ChannelState::ShuttingDown(flags) => {
            flags.contains(ShuttingDownFlags::WAITING_COMMITMENT_CONFIRMATION)
        }
        _ => false,
    }
}

/// Single-source-of-truth filter for a live received TLC eligible to participate in invoice
/// settlement or expiry reconciliation.
fn get_live_received_tlc_for_settlement(
    state: &ChannelActorState,
    tlc_id: u64,
) -> Option<&TlcInfo> {
    if state.is_closed() || state.ensure_v2_not_quarantined().is_err() {
        return None;
    }
    state
        .get_received_tlc(TLCId::Received(tlc_id))
        // Hold settlement retries must still see TLCs already handed to the durable
        // fulfill queue; omitting one part makes a fulfilled MPP set look incomplete.
        // Unapplied or failed TLCs (removed or queued with RemoveTlcFail) must never count
        // toward invoice fulfillment or they can cause wrong-asset/MPP underpayment.
        .filter(|tlc_info| {
            tlc_info.applied_flags.contains(AppliedFlags::ADD)
                && tlc_info.forwarding_tlc.is_none()
                && !state.is_waiting_forward_result_for_received_tlc(tlc_info.tlc_id)
                && !is_tlc_failed_or_queued_fail(state, tlc_info)
        })
}

fn make_sttlement_context<S: ChannelActorStateStore>(
    channel_id: Hash256,
    tlc_id: u64,
    store: &S,
) -> Option<TlcSettlementContext> {
    let state = store.get_channel_actor_state(&channel_id)?;
    get_live_received_tlc_for_settlement(&state, tlc_id).map(|tlc_info| {
        TlcSettlementContext::new(tlc_info, channel_id, state.funding_udt_type_script.clone())
    })
}

pub struct TlcSettlement {
    channel_id: Hash256,
    remove_tlc_command: RemoveTlcCommand,
}

impl TlcSettlement {
    pub fn new(channel_id: Hash256, remove_tlc_command: RemoveTlcCommand) -> Self {
        Self {
            channel_id,
            remove_tlc_command,
        }
    }

    pub fn channel_id(&self) -> Hash256 {
        self.channel_id
    }

    pub fn tlc_id(&self) -> u64 {
        self.remove_tlc_command.id
    }

    pub fn remove_tlc_command(&self) -> &RemoveTlcCommand {
        &self.remove_tlc_command
    }
}
