//! Scenario-agnostic online `ShadowModel` oracle mounted directly on [`crate::harness::Harness`].
//!
//! Audits every observed `ChannelState`, `PaymentStatus`, and `CkbInvoiceStatus` transition
//! against strict legal state-transition edge tables during live execution (both on store
//! commits inside `Harness::step()` and on RPC returns), catching illegal intermediate
//! regressions even if they later self-heal before quiescence.

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;

use anyhow::{bail, Result};
use fiber_store::StorageBackend as _;
use fnn::fiber::channel::ChannelActorStateStore;
use fnn::fiber::graph::NetworkGraphStateStore;
use fnn::fiber::payment::PaymentSessionExt;
use fnn::fiber::{ChannelState, Hash256, PaymentStatus};
use fnn::fiber_types::{CloseFlags, PaymentSessionKey};
use fnn::invoice::{CkbInvoiceStatus, InvoiceStore};
use fnn::store::Store;

use crate::host::NAMES;

/// Legal state-transition classifier for [`ChannelState`].
pub fn is_legal_channel_transition(prev: ChannelState, next: ChannelState) -> bool {
    if prev == next {
        return true;
    }
    match (prev, next) {
        // Opening progression (allowing same-variant flag updates and multi-step jumps between
        // observation ticks; never allowing backward phase regressions).
        (
            ChannelState::NegotiatingFunding(_),
            ChannelState::NegotiatingFunding(_)
            | ChannelState::CollaboratingFundingTx(_)
            | ChannelState::SigningCommitment(_)
            | ChannelState::AwaitingTxSignatures(_)
            | ChannelState::AwaitingChannelReady(_)
            | ChannelState::ChannelReady
            | ChannelState::ShuttingDown(_)
            | ChannelState::Closed(_),
        ) => true,
        (
            ChannelState::CollaboratingFundingTx(_),
            ChannelState::CollaboratingFundingTx(_)
            | ChannelState::SigningCommitment(_)
            | ChannelState::AwaitingTxSignatures(_)
            | ChannelState::AwaitingChannelReady(_)
            | ChannelState::ChannelReady
            | ChannelState::ShuttingDown(_)
            | ChannelState::Closed(_),
        ) => true,
        // External-funding V2 transitions from CollaboratingFundingTx into
        // NegotiatingFunding(AWAITING_EXTERNAL_FUNDING) once TxCompleteV2 finishes.
        (ChannelState::CollaboratingFundingTx(_), ChannelState::NegotiatingFunding(flags))
            if flags.contains(
                fnn::fiber_types::NegotiatingFundingFlags::AWAITING_EXTERNAL_FUNDING,
            ) =>
        {
            true
        }
        (
            ChannelState::SigningCommitment(_),
            ChannelState::SigningCommitment(_)
            | ChannelState::AwaitingTxSignatures(_)
            | ChannelState::AwaitingChannelReady(_)
            | ChannelState::ChannelReady
            | ChannelState::ShuttingDown(_)
            | ChannelState::Closed(_),
        ) => true,
        (
            ChannelState::AwaitingTxSignatures(_),
            ChannelState::AwaitingTxSignatures(_)
            | ChannelState::AwaitingChannelReady(_)
            | ChannelState::ChannelReady
            | ChannelState::ShuttingDown(_)
            | ChannelState::Closed(_),
        ) => true,
        (
            ChannelState::AwaitingChannelReady(_),
            ChannelState::AwaitingChannelReady(_)
            | ChannelState::ChannelReady
            | ChannelState::ShuttingDown(_)
            | ChannelState::Closed(_),
        ) => true,
        // Operational -> ShuttingDown / Closed / Stale
        (
            ChannelState::ChannelReady,
            ChannelState::ShuttingDown(_) | ChannelState::Closed(_) | ChannelState::Stale,
        ) => true,
        // Stale quarantine can only converge to Closed (never back to ChannelReady)
        (ChannelState::Stale, ChannelState::Closed(_)) => true,
        // ShuttingDown -> finer ShuttingDown flags, Stale (backup restore quarantine), or Closed
        (
            ChannelState::ShuttingDown(_),
            ChannelState::ShuttingDown(_) | ChannelState::Stale | ChannelState::Closed(_),
        ) => true,
        // Closed -> Closed must preserve the exact close-class once settled; while
        // `WAITING_ONCHAIN_SETTLEMENT` is still active on `old_flags`, a competing force-close
        // chain reorg may legitimately switch between uncooperative close classes
        // (`UNCOOPERATIVE_LOCAL` <-> `UNCOOPERATIVE_REMOTE`), and the winning commitment may
        // already have settled (`!new_wait`) before the next poll sample. Cooperative,
        // `ABANDONED`/`FUNDING_ABORTED`, and already-settled close classes are strictly immutable,
        // and `WAITING_ONCHAIN_SETTLEMENT` may never be re-entered once cleared.
        (ChannelState::Closed(old_flags), ChannelState::Closed(new_flags)) => {
            let abort_mask = CloseFlags::ABANDONED | CloseFlags::FUNDING_ABORTED;
            if (old_flags & abort_mask) != (new_flags & abort_mask) {
                return false;
            }
            let uncoop_mask = CloseFlags::UNCOOPERATIVE_LOCAL | CloseFlags::UNCOOPERATIVE_REMOTE;
            let class_mask = CloseFlags::COOPERATIVE | uncoop_mask | abort_mask;
            let old_wait = old_flags.contains(CloseFlags::WAITING_ONCHAIN_SETTLEMENT);
            let new_wait = new_flags.contains(CloseFlags::WAITING_ONCHAIN_SETTLEMENT);
            let old_conf = old_flags.contains(CloseFlags::ONCHAIN_SETTLEMENT_CONFIRMED);
            let new_conf = new_flags.contains(CloseFlags::ONCHAIN_SETTLEMENT_CONFIRMED);
            // Once settlement wait is cleared, it may never be re-entered; while waiting,
            // ONCHAIN_SETTLEMENT_CONFIRMED may not regress back to false.
            if !old_wait && (new_wait || new_conf) {
                return false;
            }
            if old_wait && new_wait && old_conf && !new_conf {
                return false;
            }
            let old_class = old_flags & class_mask;
            let new_class = new_flags & class_mask;
            if old_class != new_class {
                let both_uncoop = !old_class.is_empty()
                    && !new_class.is_empty()
                    && (old_class & !uncoop_mask).is_empty()
                    && (new_class & !uncoop_mask).is_empty();
                return old_wait && both_uncoop;
            }
            true
        }
        _ => false,
    }
}

/// Legal state-transition classifier for [`PaymentStatus`].
///
/// Production `calc_payment_status()` (`crates/fiber-types/src/payment.rs:1219-1229`) returns
/// `Created` between failed retry attempts while `retry_times() < try_limit`, and
/// `send_payment_with_payment_data` allows retrying a `Failed` session (`Failed -> Created |
/// Inflight | Success`), while on-chain preimage reconciliation can settle a previously `Failed`
/// session to `Success`. `Success` is strictly terminal and may never regress.
pub fn is_legal_payment_transition(prev: PaymentStatus, next: PaymentStatus) -> bool {
    if prev == next {
        return true;
    }
    matches!(
        (prev, next),
        (
            PaymentStatus::Created,
            PaymentStatus::Inflight | PaymentStatus::Success | PaymentStatus::Failed
        ) | (
            PaymentStatus::Inflight,
            PaymentStatus::Created | PaymentStatus::Success | PaymentStatus::Failed
        ) | (
            PaymentStatus::Failed,
            PaymentStatus::Created | PaymentStatus::Inflight | PaymentStatus::Success
        )
    )
}

/// Legal state-transition classifier for [`CkbInvoiceStatus`].
///
/// Production permits `Expired -> Cancelled` (`cancel_invoice`) and `Expired -> Paid`
/// (`SettleOnChainFulfilledInvoiceCommand`), while `Paid` and `Cancelled` are strictly terminal
/// and `Received`/`Expired` cannot regress back to `Open` or `Received`.
pub fn is_legal_invoice_transition(prev: CkbInvoiceStatus, next: CkbInvoiceStatus) -> bool {
    if prev == next {
        return true;
    }
    matches!(
        (prev, next),
        (
            CkbInvoiceStatus::Open,
            CkbInvoiceStatus::Received
                | CkbInvoiceStatus::Paid
                | CkbInvoiceStatus::Cancelled
                | CkbInvoiceStatus::Expired
        ) | (
            CkbInvoiceStatus::Received,
            CkbInvoiceStatus::Paid | CkbInvoiceStatus::Cancelled | CkbInvoiceStatus::Expired
        ) | (
            CkbInvoiceStatus::Expired,
            CkbInvoiceStatus::Cancelled | CkbInvoiceStatus::Paid
        )
    )
}

/// Global scenario-agnostic online state-transition shadow model mounted on [`crate::harness::Harness`].
#[derive(Default, Debug)]
pub struct ShadowModel {
    channels: BTreeMap<(usize, Hash256), ChannelState>,
    payments: BTreeMap<(usize, PaymentSessionKey), PaymentStatus>,
    invoices: BTreeMap<(usize, Hash256), CkbInvoiceStatus>,
    transitions_checked: u64,
    violations: Vec<String>,
}

impl ShadowModel {
    /// Total state observations validated across channels, payments, and invoices.
    pub fn transitions_checked(&self) -> u64 {
        self.transitions_checked
    }

    /// Return the first recorded state-transition violation (if any) captured during passive
    /// observation calls.
    pub fn first_violation(&self) -> Option<&str> {
        self.violations.first().map(String::as_str)
    }

    /// Observe and validate a channel state for `(node, channel_id)`.
    pub fn observe_channel(
        &mut self,
        node: usize,
        channel_id: Hash256,
        state: ChannelState,
    ) -> Result<()> {
        self.transitions_checked = self.transitions_checked.saturating_add(1);
        let key = (node, channel_id);
        if let Some(&prev) = self.channels.get(&key) {
            if !is_legal_channel_transition(prev, state) {
                let name = NAMES.get(node).copied().unwrap_or("?");
                let msg = format!(
                    "ShadowModel: illegal ChannelState transition on node {name} channel {channel_id}: {prev:?} -> {state:?}"
                );
                self.violations.push(msg.clone());
                bail!("{msg}");
            }
        }
        self.channels.insert(key, state);
        Ok(())
    }

    /// Observe and validate a payment status for `(node, payment_hash)` (unscoped public payment).
    pub fn observe_payment(
        &mut self,
        node: usize,
        payment_hash: Hash256,
        status: PaymentStatus,
    ) -> Result<()> {
        self.observe_payment_key(node, PaymentSessionKey::from(payment_hash), status)
    }

    /// Observe and validate a payment status for `(node, session_key)`, preserving cross-tenant
    /// LSP isolation when multiple independent deliveries share the same hashlock.
    pub fn observe_payment_key(
        &mut self,
        node: usize,
        session_key: PaymentSessionKey,
        status: PaymentStatus,
    ) -> Result<()> {
        self.transitions_checked = self.transitions_checked.saturating_add(1);
        let key = (node, session_key);
        if let Some(&prev) = self.payments.get(&key) {
            if !is_legal_payment_transition(prev, status) {
                let name = NAMES.get(node).copied().unwrap_or("?");
                let msg = format!(
                    "ShadowModel: illegal PaymentStatus transition on node {name} payment {session_key}: {prev:?} -> {status:?}"
                );
                self.violations.push(msg.clone());
                bail!("{msg}");
            }
        }
        self.payments.insert(key, status);
        Ok(())
    }

    /// Observe and validate an invoice status for `(node, payment_hash)`.
    pub fn observe_invoice(
        &mut self,
        node: usize,
        payment_hash: Hash256,
        status: CkbInvoiceStatus,
    ) -> Result<()> {
        self.transitions_checked = self.transitions_checked.saturating_add(1);
        let key = (node, payment_hash);
        if let Some(&prev) = self.invoices.get(&key) {
            if !is_legal_invoice_transition(prev, status) {
                let name = NAMES.get(node).copied().unwrap_or("?");
                let msg = format!(
                    "ShadowModel: illegal CkbInvoiceStatus transition on node {name} invoice {payment_hash}: {prev:?} -> {status:?}"
                );
                self.violations.push(msg.clone());
                bail!("{msg}");
            }
        }
        self.invoices.insert(key, status);
        Ok(())
    }

    /// Explicitly forget tracked state for `(node, channel_id)` when a probe intentionally
    /// mutates an offline database (e.g. stale backup rollback).
    pub fn invalidate_channel(&mut self, node: usize, channel_id: &Hash256) {
        self.channels.remove(&(node, *channel_id));
    }

    /// Explicitly forget tracked invoice state for `(node, payment_hash)` when a probe
    /// intentionally resets an invoice status in SQLite to simulate a pre-transition crash.
    pub fn invalidate_invoice(&mut self, node: usize, payment_hash: &Hash256) {
        self.invoices.remove(&(node, *payment_hash));
    }

    /// Explicitly forget all tracked states for `node` when a probe intentionally performs a
    /// byte-level stale `DiskSnapshot` rollback on that node.
    pub fn invalidate_node(&mut self, node: usize) {
        self.channels.retain(|&(n, _), _| n != node);
        self.payments.retain(|&(n, _), _| n != node);
        self.invoices.retain(|&(n, _), _| n != node);
    }

    /// Audit all persisted channel states, payment sessions, and invoice statuses in `store`
    /// for `node` against the legal state-transition tables.
    pub fn audit_store(&mut self, node: usize, store: &Store) -> Result<()> {
        let mut channels = store.get_all_channel_states();
        channels.sort_unstable_by_key(|c| c.id);
        let cached = super::CachedChannelStore::from_preloaded(store, &channels);
        for ch in &channels {
            self.observe_channel(node, ch.id, ch.state)?;
        }
        let mut payments = store.get_payment_sessions_with_status(PaymentStatus::Created);
        payments.extend(store.get_payment_sessions_with_status(PaymentStatus::Inflight));
        payments.extend(store.get_payment_sessions_with_status(PaymentStatus::Success));
        payments.extend(store.get_payment_sessions_with_status(PaymentStatus::Failed));
        payments.sort_unstable_by_key(|s| s.session_key());
        for session in &payments {
            let effective = session.effective_status(&cached);
            self.observe_payment_key(node, session.session_key(), effective)?;
        }
        // Scan all persisted invoice status rows directly via `CKB_INVOICE_STATUS_PREFIX` so even
        // transient invoice regressions (`Paid -> Open`, `Cancelled -> Received`) are caught.
        let mut invoice_rows: Vec<(Hash256, CkbInvoiceStatus)> = store
            .prefix_iterator(vec![fnn::fiber_types::schema::CKB_INVOICE_STATUS_PREFIX])
            .filter_map(|(k, _)| {
                if k.len() == 33 {
                    let mut hash = [0u8; 32];
                    hash.copy_from_slice(&k[1..33]);
                    let ph = Hash256::from(hash);
                    store.get_invoice_status(&ph).map(|st| (ph, st))
                } else {
                    None
                }
            })
            .collect();
        invoice_rows.sort_unstable_by_key(|(ph, _)| *ph);
        for (ph, st) in invoice_rows {
            self.observe_invoice(node, ph, st)?;
        }
        Ok(())
    }
}
