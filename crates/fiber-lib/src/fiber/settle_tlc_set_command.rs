use std::collections::HashSet;

use crate::{
    fiber::{
        channel::{ChannelActorState, ChannelActorStateStore, RemoveTlcCommand},
        onchain_tlc_reconcile::{
            onchain_fulfilled_preimage, resolve_onchain_tlc, OnChainTlcResolution,
        },
    },
    invoice::{CkbInvoice, CkbInvoiceStatus, InvoiceStore, PreimageStore},
    utils::payment::is_invoice_fulfilled_with_jit_credit,
};
use fiber_types::{
    ChannelState, CloseFlags, Hash256, InboundTlcStatus, RemoveTlcFulfill, RemoveTlcReason,
    ShuttingDownFlags, TLCId, TlcErr, TlcErrPacket, TlcErrorCode, TlcInfo, TlcStatus,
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

#[derive(Debug)]
pub struct TlcSettlementContext {
    channel_id: Hash256,
    id: u64,
    amount: u128,
    total_amount: Option<u128>,
    shared_secret: [u8; 32],
}

impl TlcSettlementContext {
    pub fn new(tlc_info: &TlcInfo, channel_id: Hash256) -> Self {
        Self {
            channel_id,
            id: tlc_info.id(),
            amount: tlc_info.amount,
            total_amount: tlc_info.total_amount,
            shared_secret: tlc_info.shared_secret,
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
        let (already_fulfilled_count, already_fulfilled_amount) =
            self.counted_external_received_tlcs(&invoice, include_already_fulfilled);
        let mut rejected = self.leave_just_fulfilled_tlcs_with_already_fulfilled(
            &invoice,
            already_fulfilled_count,
            already_fulfilled_amount,
        );
        if self.tlcs.is_empty() {
            return rejected;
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
    ) -> (usize, u128) {
        let in_current_set: HashSet<(Hash256, u64)> = self
            .tlcs
            .iter()
            .map(|tlc| (tlc.channel_id, tlc.id))
            .collect();
        let now = crate::now_timestamp_as_millis_u64();
        let required_amount = invoice.amount.unwrap_or_default();
        let mut count = 0usize;
        let mut amount = 0u128;
        for (_, channel_id, _) in self.store.get_channel_states(None) {
            let Some(state) = self.store.get_channel_actor_state(&channel_id) else {
                continue;
            };
            let awaiting_onchain = is_closed_awaiting_onchain_settlement(&state);
            for tlc in &state.core.tlc_state.received_tlcs.tlcs {
                if tlc.payment_hash != self.payment_hash
                    || tlc.forwarding_tlc.is_some()
                    || state.is_waiting_forward_result_for_received_tlc(tlc.tlc_id)
                    || in_current_set.contains(&(channel_id, tlc.id()))
                    || self.excluded_tlcs.contains(&(channel_id, tlc.id()))
                    || is_tlc_failed_or_queued_fail(&state, tlc)
                {
                    continue;
                }
                let is_fulfilling = include_already_fulfilled && is_tlc_fulfilling(&state, tlc);
                let jit_credit = if invoice.allow_mpp()
                    || invoice.udt_type_script().is_some()
                    || !self.store.has_invoice_preimage(invoice.payment_hash())
                    || invoice
                        .trampoline_route_hint()
                        .copied()
                        .map(fiber_types::Pubkey::from)
                        != Some(state.get_remote_pubkey())
                {
                    0
                } else {
                    self.store
                        .get_jit_reserve_credit(&channel_id)
                        .map(|record| {
                            if let Some((applied_id, applied_hash, applied_amount)) =
                                record.applied_credit
                            {
                                if applied_id == tlc.id() && applied_hash == tlc.payment_hash {
                                    return u128::from(applied_amount);
                                }
                            }
                            if record
                                .reserved_tlc
                                .is_none_or(|r| r == (tlc.id(), tlc.payment_hash))
                                && required_amount > u128::from(record.reserve_credit_remaining)
                            {
                                u128::from(record.reserve_credit_remaining)
                            } else {
                                0
                            }
                        })
                        .unwrap_or(0)
                };
                let is_closed_claimable = if awaiting_onchain
                    && matches!(
                        tlc.status,
                        TlcStatus::Inbound(
                            InboundTlcStatus::Committed | InboundTlcStatus::LocalRemoved
                        )
                    )
                    && (invoice.allow_mpp()
                        || tlc.amount.saturating_add(jit_credit) >= required_amount)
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
                    count += 1;
                    amount = amount.saturating_add(tlc.amount);
                }
            }
        }
        (count, amount)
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
        let invoice_hint = invoice
            .trampoline_route_hint()
            .copied()
            .map(fiber_types::Pubkey::from);
        let invoice_is_ckb = invoice.udt_type_script().is_none();

        let has_invoice_preimage = self.store.has_invoice_preimage(&self.payment_hash);
        let invoice_amount = invoice.amount;

        let Some(index) = self.tlcs.iter().position(|tlc| {
            if tlc.amount >= required_amount {
                return true;
            }
            if invoice.allow_mpp() || !invoice_is_ckb || !has_invoice_preimage {
                return false;
            }
            let Some(invoice_amount) = invoice_amount else {
                return false;
            };
            let Some(hint) = invoice_hint else {
                return false;
            };
            let Some(channel_state) = self.store.get_channel_actor_state(&tlc.channel_id) else {
                return false;
            };
            if channel_state.get_remote_pubkey() != hint {
                return false;
            }
            let jit_credit = self
                .store
                .get_jit_reserve_credit(&tlc.channel_id)
                .filter(|record| {
                    record.reserved_tlc.is_none()
                        || record.reserved_tlc == Some((tlc.id, self.payment_hash))
                })
                .map(|record| u128::from(record.reserve_credit_remaining))
                .unwrap_or(0);
            invoice_amount > jit_credit && tlc.amount.saturating_add(jit_credit) >= required_amount
        }) else {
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
        self.verify_mpp_tlcs_have_consistent_total_amount(invoice)?;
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
                if self.is_hold_tlc_set {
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
            collect_onchain_fulfilled_received_tlcs(self.store, self.payment_hash);
        if invoice.allow_mpp()
            && fulfilled_received_tlcs.len() > 1
            && !fulfilled_received_tlcs
                .windows(2)
                .all(|w| w[0].1.total_amount == w[1].1.total_amount)
        {
            tracing::error!(
                "On-chain fulfilled TLCs have inconsistent total_amount for payment hash {}",
                self.payment_hash
            );
            return false;
        }

        let has_invoice_preimage = self.store.has_invoice_preimage(&self.payment_hash);
        let jit_credit = if invoice.allow_mpp() || invoice.udt_type_script().is_some() {
            0
        } else {
            let invoice_hint = invoice
                .trampoline_route_hint()
                .copied()
                .map(fiber_types::Pubkey::from);
            fulfilled_received_tlcs
                .iter()
                .filter_map(|(channel_id, tlc)| {
                    let record = self.store.get_jit_reserve_credit(channel_id)?;
                    if let Some((applied_id, applied_hash, applied_amount)) = record.applied_credit
                    {
                        if applied_id == tlc.id() && applied_hash == self.payment_hash {
                            return Some(applied_amount);
                        }
                    }
                    if !has_invoice_preimage {
                        return None;
                    }
                    if invoice
                        .amount
                        .is_none_or(|amt| amt <= u128::from(record.reserve_credit_remaining))
                    {
                        return None;
                    }
                    let channel_state = self.store.get_channel_actor_state(channel_id)?;
                    if invoice_hint != Some(channel_state.get_remote_pubkey()) {
                        return None;
                    }
                    if record.reserved_tlc.is_some()
                        && record.reserved_tlc != Some((tlc.id(), self.payment_hash))
                    {
                        return None;
                    }
                    (record.reserve_credit_remaining > 0).then_some(record.reserve_credit_remaining)
                })
                .next()
                .unwrap_or(0)
        };
        let tlc_infos: Vec<&TlcInfo> = fulfilled_received_tlcs.iter().map(|(_, tlc)| tlc).collect();
        if is_invoice_fulfilled_with_jit_credit(&invoice, tlc_infos, jit_credit) {
            self.store
                .update_invoice_status(&self.payment_hash, CkbInvoiceStatus::Paid)
                .expect("update invoice status failed");
            for (channel_id, tlc) in &fulfilled_received_tlcs {
                if let Some(mut record) = self.store.get_jit_reserve_credit(channel_id) {
                    let mut changed = false;
                    if record
                        .applied_credit
                        .is_some_and(|(id, hash, _)| id == tlc.id() && hash == self.payment_hash)
                    {
                        record.applied_credit = None;
                        changed = true;
                    } else if jit_credit > 0
                        && record.reserve_credit_remaining == jit_credit
                        && invoice.amount.is_some_and(|amt| tlc.amount < amt)
                        && record
                            .reserved_tlc
                            .is_none_or(|r| r == (tlc.id(), self.payment_hash))
                    {
                        record.reserve_credit_remaining = 0;
                        record.reserved_tlc = None;
                        changed = true;
                    }
                    if changed {
                        if record.reserve_credit_remaining == 0
                            && record.applied_credit.is_none()
                            && !record.awaiting_funding_confirmation
                        {
                            self.store.delete_jit_reserve_credit(channel_id);
                        } else {
                            self.store.insert_jit_reserve_credit(record);
                        }
                    }
                }
            }
            true
        } else {
            false
        }
    }
}

fn collect_onchain_fulfilled_received_tlcs(
    store: &impl ChannelActorStateStore,
    payment_hash: Hash256,
) -> Vec<(Hash256, TlcInfo)> {
    store
        .get_channel_states(None)
        .into_iter()
        .filter_map(|(_, channel_id, _)| store.get_channel_actor_state(&channel_id))
        .flat_map(|state| {
            let channel_id = state.get_id();
            let waiting_forward_tlc_tasks = state.core.waiting_forward_tlc_tasks;
            state
                .core
                .tlc_state
                .received_tlcs
                .tlcs
                .into_iter()
                .filter(move |tlc| {
                    tlc.forwarding_tlc.is_none()
                        && !waiting_forward_tlc_tasks.contains_key(&tlc.tlc_id)
                })
                .map(move |tlc| (channel_id, tlc))
        })
        .filter_map(|(channel_id, tlc)| {
            if tlc.payment_hash != payment_hash {
                return None;
            }
            let Some(RemoveTlcReason::RemoveTlcFulfill(fulfill)) = &tlc.removed_reason else {
                return None;
            };
            let preimage = onchain_fulfilled_preimage(&channel_id, store, &tlc)?;
            (preimage == fulfill.payment_preimage).then_some((channel_id, tlc))
        })
        .collect()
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
    if state.is_closed() {
        return None;
    }
    let tlc_id = TLCId::Received(tlc_id);
    state
        .get_received_tlc(tlc_id)
        // Hold settlement retries must still see TLCs already handed to the durable
        // fulfill queue; omitting one part makes a fulfilled MPP set look incomplete.
        // Failed TLCs (removed or queued with RemoveTlcFail) must never count toward
        // invoice fulfillment or they can cause MPP underpayment.
        .filter(|tlc_info| {
            tlc_info.forwarding_tlc.is_none()
                && !state.is_waiting_forward_result_for_received_tlc(tlc_info.tlc_id)
                && !is_tlc_failed_or_queued_fail(&state, tlc_info)
        })
        .map(|tlc_info| TlcSettlementContext::new(tlc_info, channel_id))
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
