use std::collections::HashSet;

use ckb_types::core::EpochNumberWithFraction;
use ckb_types::packed::Script;

use crate::{
    fiber::{
        channel::{tlc_expiry_delay, ChannelActorState, ChannelActorStateStore, RemoveTlcCommand},
        onchain_tlc_reconcile::{
            onchain_confirmed_received_fulfill_preimage, resolve_onchain_tlc, OnChainTlcResolution,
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

pub struct SettleTlcSetCommand<'s, S> {
    payment_hash: Hash256,
    is_hold_tlc_set: bool,
    allow_received_invoice: bool,
    excluded_tlcs: HashSet<(Hash256, u64)>,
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
    pub fn new(payment_hash: Hash256, channel_tlc_ids: Vec<(Hash256, u64)>, store: &'s S) -> Self {
        if channel_tlc_ids.is_empty() {
            Self::new_hold_tlc_set(payment_hash, store)
        } else {
            Self::new_immediate_tlc_set(payment_hash, channel_tlc_ids, store)
        }
    }

    pub fn new_immediate_tlc_set(
        payment_hash: Hash256,
        channel_tlc_ids: Vec<(Hash256, u64)>,
        store: &'s S,
    ) -> Self {
        let tlcs: Vec<_> = channel_tlc_ids
            .into_iter()
            .filter_map(|(channel_id, tlc_id)| make_sttlement_context(channel_id, tlc_id, store))
            .collect();
        Self {
            payment_hash,
            tlcs,
            store,
            is_hold_tlc_set: false,
            allow_received_invoice: false,
            excluded_tlcs: HashSet::new(),
        }
    }

    pub fn new_hold_tlc_set(payment_hash: Hash256, store: &'s S) -> Self {
        Self::new_hold_tlc_set_excluding(payment_hash, store, false, &HashSet::new())
    }

    pub fn new_hold_tlc_set_excluding(
        payment_hash: Hash256,
        store: &'s S,
        allow_received_invoice: bool,
        excluded_tlcs: &HashSet<(Hash256, u64)>,
    ) -> Self {
        let tlcs = store
            .get_payment_hold_tlcs(payment_hash)
            .iter()
            .filter(|hold_tlc| !excluded_tlcs.contains(&(hold_tlc.channel_id, hold_tlc.tlc_id)))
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
            excluded_tlcs: excluded_tlcs.clone(),
        }
    }

    pub fn new_received_hold_tlc_set(payment_hash: Hash256, store: &'s S) -> Self {
        Self::new_hold_tlc_set_excluding(payment_hash, store, true, &HashSet::new())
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

        if invoice_status == CkbInvoiceStatus::Paid && self.is_selected_paid_mpp_replay(&invoice) {
            // Selected multipart shards persisted in `payment_hold_tlcs` before the invoice
            // became `Received`/`Paid` must still be replayed after restart even if a sibling
            // channel already settled and marked the invoice `Paid`.
            return self.try_settle_all();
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
        let mut rejected =
            self.leave_just_fulfilled_tlcs_with_already_fulfilled(&invoice, &external);
        rejected.extend(pre_rejected);
        if self.tlcs.is_empty() {
            // If all remaining claimable parts of a complete manual invoice live on force-closed
            // channels awaiting on-chain settlement, still transition `Open -> Received` so the
            // operator can call `settle_invoice` and reveal the preimage to the watchtower.
            let onchain_complete = if invoice.allow_mpp() {
                if external.count > 0 && !external.has_inconsistent_total_amount {
                    if let Some(declared_total_amount) = external.declared_total_amount {
                        let required_total = invoice.amount.unwrap_or(declared_total_amount);
                        declared_total_amount >= invoice.amount.unwrap_or_default()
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
                if invoice.allow_mpp() {
                    for settlement in &rejected {
                        self.store.remove_payment_hold_tlc(
                            &self.payment_hash,
                            &settlement.channel_id(),
                            settlement.tlc_id(),
                        );
                    }
                }
                self.mark_invoice_as_received_if_still_open(&invoice_status);
            }
            return rejected;
        }

        // Persist the selected TLC(s) in `payment_hold_tlcs` (and prune any non-selected/overpaid
        // multipart TLCs) before marking the invoice `Received`, so crash recovery via
        // `SettleReceivedHoldTlcSet` replays every selected fulfill (even if a sibling shard
        // already marked an MPP invoice `Paid`) while competing TLCs are rejected.
        if !self.is_hold_tlc_set && invoice_status == CkbInvoiceStatus::Open {
            let existing_holds = if invoice.allow_mpp() {
                self.store.get_payment_hold_tlcs(self.payment_hash)
            } else {
                persisted_single_path_holds
            };
            for tlc in &self.tlcs {
                if !existing_holds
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
        if invoice.allow_mpp() {
            for settlement in &rejected {
                self.store.remove_payment_hold_tlc(
                    &self.payment_hash,
                    &settlement.channel_id(),
                    settlement.tlc_id(),
                );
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
                let is_fulfilling = include_already_fulfilled && is_tlc_fulfilling(&state, tlc);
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
                        OnChainTlcResolution::Unknown => tlc.expiry > now,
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
                            let tlc_declared_total = tlc.total_amount.unwrap_or(tlc.amount);
                            if tlc.total_amount != first_total_amount
                                || external.declared_total_amount != Some(tlc_declared_total)
                            {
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
        external: &ExternalReceivedTlcs,
    ) -> Vec<TlcSettlement> {
        if invoice.allow_mpp() {
            self.leave_just_fulfilled_tlcs_for_mpp_invoice(invoice, external)
        } else {
            self.leave_just_fulfilled_tlcs_for_non_mpp_invoice(invoice, external.count)
        }
    }

    fn leave_just_fulfilled_tlcs_for_mpp_invoice(
        &mut self,
        invoice: &CkbInvoice,
        external: &ExternalReceivedTlcs,
    ) -> Vec<TlcSettlement> {
        let Some(first_tlc) = self.tlcs.first() else {
            return Vec::new();
        };

        let declared_total_amount = first_tlc.total_amount_or_amount();
        if external.count > 0 {
            let external_consistent = !external.has_inconsistent_total_amount
                && external.first_total_amount == Some(first_tlc.total_amount)
                && external.declared_total_amount == Some(declared_total_amount);
            if !external_consistent {
                tracing::error!(
                    "TLCs have inconsistent total_amount across open and external shards for payment hash {}",
                    self.payment_hash
                );
                return self.reject_all(TlcErrorCode::IncorrectOrUnknownPaymentDetails);
            }
        }
        if declared_total_amount < invoice.amount.unwrap_or_default() {
            return self.reject_all(TlcErrorCode::IncorrectOrUnknownPaymentDetails);
        }
        // The invoice amount is authoritative when present. A payer-declared total
        // that exceeds it must not be able to block settlement, including for TLCs
        // persisted before acceptance-time validation was added.
        let total_amount = invoice.amount.unwrap_or(declared_total_amount);

        let mut accumulated_amount = external.amount;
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
            CkbInvoiceStatus::Paid => {
                if self.is_selected_paid_mpp_replay(invoice) {
                    Ok(())
                } else {
                    Err(TlcErrorCode::HoldTlcTimeout)
                }
            }
        }
    }

    fn is_selected_paid_mpp_replay(&self, invoice: &CkbInvoice) -> bool {
        self.is_hold_tlc_set
            && self.allow_received_invoice
            && invoice.allow_mpp()
            && self.store.get_preimage(&self.payment_hash).is_some()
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
/// so once no claimable received TLCs remain, the status advances to `Expired` rather than
/// reverting to `Open`. If at least one claimable received TLC is still held (for example, a
/// partial MPP shard that CCH/trampoline settlement can still fulfill), keep the invoice
/// `Received`. Returns `true` if transitioned.
pub fn expire_received_invoice_if_unfulfillable<S>(store: &S, payment_hash: Hash256) -> bool
where
    S: InvoiceStore + PreimageStore + ChannelActorStateStore,
{
    expire_received_invoice_if_unfulfillable_with_timeout(store, payment_hash, false)
}

/// Same as `expire_received_invoice_if_unfulfillable`, additionally permitting a `Received`
/// invoice whose preimage is already known to advance to `Expired` when the caller has concrete
/// received-TLC timeout/failure evidence and zero claimable or fulfilled TLCs remain.
pub fn expire_received_invoice_if_unfulfillable_with_timeout<S>(
    store: &S,
    payment_hash: Hash256,
    received_tlc_timed_out: bool,
) -> bool
where
    S: InvoiceStore + PreimageStore + ChannelActorStateStore,
{
    if store.get_invoice_status(&payment_hash) != Some(CkbInvoiceStatus::Received) {
        return false;
    }
    let has_preimage = store.get_preimage(&payment_hash).is_some();
    let Some(invoice) = store.get_invoice(&payment_hash) else {
        return false;
    };
    let now = crate::now_timestamp_as_millis_u64();
    let mut seen = HashSet::new();
    let mut claimable_tlcs: Vec<(u128, Option<u128>)> = Vec::new();
    let mut has_onchain_timed_out_received_tlc = received_tlc_timed_out;

    for hold in store.get_payment_hold_tlcs(payment_hash) {
        let Some(state) = store.get_channel_actor_state(&hold.channel_id) else {
            continue;
        };
        if state.is_closed() || state.ensure_v2_not_quarantined().is_err() {
            continue;
        }
        let Some(tlc) = state.get_received_tlc(TLCId::Received(hold.tlc_id)) else {
            continue;
        };
        if tlc.forwarding_tlc.is_some()
            || state.is_waiting_forward_result_for_received_tlc(tlc.tlc_id)
            || is_tlc_failed_or_queued_fail(&state, tlc)
            || !is_tlc_eligible_for_invoice(&state, tlc, &invoice)
        {
            continue;
        }
        let delay_epoch = EpochNumberWithFraction::from_full_value(state.commitment_delay_epoch);
        if tlc.expiry > now.saturating_add(tlc_expiry_delay(&delay_epoch))
            && seen.insert((hold.channel_id, tlc.tlc_id))
        {
            claimable_tlcs.push((tlc.amount, tlc.total_amount));
        }
    }

    for channel_id in store.get_channel_ids_by_payment_hash(&payment_hash) {
        let Some(state) = store.get_channel_actor_state(&channel_id) else {
            continue;
        };
        if !state.is_closed() {
            // An open channel with any live, non-failed, or already-fulfilled received TLC for
            // a revealed-preimage invoice must not expire the invoice.
            if has_preimage
                && state.core.tlc_state.received_tlcs.tlcs.iter().any(|tlc| {
                    tlc.payment_hash == payment_hash
                        && tlc.forwarding_tlc.is_none()
                        && is_tlc_eligible_for_invoice(&state, tlc, &invoice)
                        && ((!tlc.applied_flags.contains(AppliedFlags::REMOVE)
                            && !is_tlc_failed_or_queued_fail(&state, tlc))
                            || matches!(
                                tlc.removed_reason,
                                Some(RemoveTlcReason::RemoveTlcFulfill(_))
                            ))
                })
            {
                return false;
            }
            continue;
        }
        for tlc in &state.core.tlc_state.received_tlcs.tlcs {
            if tlc.payment_hash != payment_hash
                || tlc.forwarding_tlc.is_some()
                || state.is_waiting_forward_result_for_received_tlc(tlc.tlc_id)
                || !is_tlc_eligible_for_invoice(&state, tlc, &invoice)
            {
                continue;
            }
            if crate::fiber::onchain_tlc_reconcile::onchain_confirmed_received_fulfill_preimage(
                &state, store, tlc,
            )
            .is_some()
            {
                return false;
            }
            match resolve_onchain_tlc(
                &channel_id,
                store,
                tlc.tlc_id,
                tlc.payment_hash,
                tlc.hash_algorithm,
            ) {
                OnChainTlcResolution::Fulfilled(_) => return false,
                OnChainTlcResolution::SettledWithoutPreimage
                | OnChainTlcResolution::SettledWithInvalidPreimage => {
                    has_onchain_timed_out_received_tlc = true;
                }
                OnChainTlcResolution::Unknown => {
                    let uncommitted_local_remove =
                        matches!(
                            tlc.status,
                            TlcStatus::Inbound(InboundTlcStatus::RemoveAckConfirmed)
                        ) && !tlc.applied_flags.contains(AppliedFlags::REMOVE)
                            && !tlc
                                .applied_flags
                                .contains(AppliedFlags::LOCAL_REMOVE_COMMITTED);
                    if is_closed_awaiting_onchain_settlement(&state)
                        && !is_tlc_failed_or_queued_fail(&state, tlc)
                        && (matches!(
                            tlc.status,
                            TlcStatus::Inbound(
                                InboundTlcStatus::Committed | InboundTlcStatus::LocalRemoved
                            )
                        ) || uncommitted_local_remove)
                    {
                        if has_preimage {
                            // Never expire a revealed-preimage invoice while a closed channel
                            // still has an unresolved received TLC awaiting on-chain settlement.
                            return false;
                        }
                        if tlc.expiry > now && seen.insert((channel_id, tlc.tlc_id)) {
                            claimable_tlcs.push((tlc.amount, tlc.total_amount));
                        }
                    }
                }
            }
        }
    }

    // Preserve existing semantics for invoices with an already-revealed preimage unless
    // we have concrete on-chain timeout evidence and no remaining claimable TLCs.
    if has_preimage && !has_onchain_timed_out_received_tlc {
        return false;
    }

    let still_fulfillable = if invoice.allow_mpp() {
        if let Some(required_amount) = invoice.amount() {
            claimable_tlcs
                .iter()
                .fold(0u128, |acc, (amt, _)| acc.saturating_add(*amt))
                >= required_amount
        } else {
            // Amountless MPP: check whether any declared total_amount group can still reach its
            // declared total (matching SettleTlcSetCommand's amount check).
            let mut totals_by_declared: std::collections::HashMap<u128, u128> =
                std::collections::HashMap::new();
            for (amt, declared_total) in &claimable_tlcs {
                let target = declared_total.unwrap_or(*amt);
                if target > 0 {
                    let entry = totals_by_declared.entry(target).or_insert(0);
                    *entry = entry.saturating_add(*amt);
                }
            }
            totals_by_declared
                .into_iter()
                .any(|(target, sum)| sum >= target)
        }
    } else {
        let required_amount = invoice.amount().unwrap_or(1);
        claimable_tlcs
            .iter()
            .any(|(amt, _)| *amt >= required_amount)
    };
    if still_fulfillable {
        return false;
    }

    let result = if has_preimage {
        store.expire_received_invoice_after_timeout(&payment_hash)
    } else {
        store.expire_received_invoice_if_unsettled(&payment_hash)
    };
    match result {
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
pub fn reconcile_received_invoices_expiry<S>(store: &S) -> Vec<Hash256>
where
    S: InvoiceStore + PreimageStore + ChannelActorStateStore,
{
    let mut expired = Vec::new();
    for payment_hash in store.list_received_invoice_hashes() {
        if store.get_preimage(&payment_hash).is_none()
            && expire_received_invoice_if_unfulfillable(store, payment_hash)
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
            let eligible_tlcs: Vec<TlcInfo> = state
                .core
                .tlc_state
                .received_tlcs
                .tlcs
                .iter()
                .filter(|tlc| {
                    tlc.payment_hash == payment_hash
                        && tlc.forwarding_tlc.is_none()
                        && !state.is_waiting_forward_result_for_received_tlc(tlc.tlc_id)
                        && is_tlc_eligible_for_invoice(&state, tlc, invoice)
                })
                .filter_map(|tlc| {
                    let Some(RemoveTlcReason::RemoveTlcFulfill(fulfill)) = &tlc.removed_reason
                    else {
                        return None;
                    };
                    let preimage = onchain_confirmed_received_fulfill_preimage(&state, store, tlc)?;
                    (preimage == fulfill.payment_preimage).then(|| tlc.clone())
                })
                .collect();
            eligible_tlcs
        })
        .collect()
}

pub(crate) fn is_tlc_eligible_for_invoice(
    state: &ChannelActorState,
    tlc: &TlcInfo,
    invoice: &CkbInvoice,
) -> bool {
    tlc.applied_flags.contains(AppliedFlags::ADD)
        && state.funding_udt_type_script.as_ref() == invoice.udt_type_script()
        && tlc.hash_algorithm == invoice.hash_algorithm().copied().unwrap_or_default()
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

fn make_sttlement_context<S: ChannelActorStateStore>(
    channel_id: Hash256,
    tlc_id: u64,
    store: &S,
) -> Option<TlcSettlementContext> {
    let state = store.get_channel_actor_state(&channel_id)?;
    if state.is_closed() || state.ensure_v2_not_quarantined().is_err() {
        return None;
    }
    let tlc_id = TLCId::Received(tlc_id);
    state
        .get_received_tlc(tlc_id)
        // Hold settlement retries must still see TLCs already handed to the durable
        // fulfill queue; omitting one part makes a fulfilled MPP set look incomplete.
        // Unapplied or failed TLCs (removed or queued with RemoveTlcFail) must never count
        // toward invoice fulfillment or they can cause wrong-asset/MPP underpayment.
        .filter(|tlc_info| {
            tlc_info.applied_flags.contains(AppliedFlags::ADD)
                && tlc_info.forwarding_tlc.is_none()
                && !state.is_waiting_forward_result_for_received_tlc(tlc_info.tlc_id)
                && !is_tlc_failed_or_queued_fail(&state, tlc_info)
        })
        .map(|tlc_info| {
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
