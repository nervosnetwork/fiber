use std::time::Duration;

use anyhow::{anyhow, ensure, Context, Result};
use fiber_json_types::{
    ChannelSigningTransition, CkbInvoiceStatus as JsonInvoiceStatus, GetInvoiceResult,
    GetPaymentCommandResult, InvoiceResult, PaymentStatus as JsonPaymentStatus,
};
use fnn::ckb::contracts::{get_script_by_contract, Contract};
use fnn::fiber::channel::ChannelActorStateStore;
use fnn::fiber::gossip::{GossipMessageStore, GossipMessageUpdates};
use fnn::fiber::graph::NetworkGraphStateStore;
use fnn::fiber::payment::{PaymentSessionExt, SendPaymentCommand};
use fnn::fiber::types::BroadcastMessageWithTimestamp;
use fnn::fiber::{
    ChannelState, FiberActorCommand, Hash256, NetworkActorMessage, PaymentStatus,
    PublicNetworkEvent,
};
use fnn::fiber_types::{CloseFlags, HashAlgorithm};
use fnn::invoice::{CkbInvoiceStatus, Currency, InvoiceBuilder, InvoiceStore};
use fnn::lsp::{
    HostedTenantStatus, LspPaymentDelivery, LspPaymentDeliveryStatus, LspServiceMessage, TenantId,
};
use fnn::simulation;
use fnn::store::NodeNamespace;
use rand::seq::SliceRandom;
use rand::{rngs::StdRng, Rng, SeedableRng};
use tokio::sync::oneshot;

use crate::chain_fault::{ChainEndpoint, ChainFault};
use crate::host::{send, NAMES};
use crate::lsp::{
    ClientSignerAttack, LspRpcFault, LspTamperKind, RefusalTarget, RpcFloodKind, RpcFloodSpec,
    SdkSignerFault, WalletCommand, WALLET_HOSTS,
};
use crate::sqlite_vfs::DiskFault;

use super::funding::{Edge, OpeningFault};
use super::{domain_rng, receive, Driver, FUNDING_AMOUNT};

const FIXTURE_LSP_NODE: usize = 1;
const PUBLIC_PAYER_A: usize = 0;
const TENANT_FUNDING_AMOUNT: u128 = 50_000 * 100_000_000;
const LSP_BUFFER_DURATION_MS: u64 = 5_000;
const WATCHTOWER_HOLD_TTL_MS: u64 = 30 * 60 * 1000;

pub(super) struct RandomLspState {
    pub(super) lsp_node: usize,
    pub(super) tenant_ids: Vec<TenantId>,
    pub(super) tenant_channels: Vec<Hash256>,
    pub(super) secondary_channel_0: Hash256,
}

pub(super) struct RandomLspSummary {
    pub(super) payments: usize,
    pub(super) succeeded: usize,
    pub(super) cancelled_invoices: usize,
    pub(super) expired_long_offline: usize,
    pub(super) crashes_injected: usize,
    pub(super) lsp_crashes_injected: usize,
    pub(super) sdk_faults_injected: usize,
    pub(super) token_refreshes: usize,
    pub(super) closing_sigs_applied: usize,
    pub(super) duplicates_injected: usize,
    pub(super) responses_dropped: usize,
    pub(super) concurrent_payments: usize,
    pub(super) self_funded_watchtower: bool,
    pub(super) replacement_public_edge: Option<Edge>,
}

/// Universal LSP invariant: whenever a hosted tenant's runtime is `Cold`, none of its channels
/// may be reported as `online == true`.
fn assert_cold_tenants_channels_offline(status: &HostedTenantStatus) -> Result<()> {
    if status.runtime_status == fnn::lsp::TenantRuntimeStatus::Cold {
        for ch in &status.channels {
            ensure!(
                !ch.online,
                "LSP cold-offline invariant violated: tenant {} is Cold but channel {} still reports online == true",
                status.record.tenant_id,
                ch.channel.channel_id,
            );
        }
    }
    Ok(())
}

impl Driver {
    pub(super) fn assert_all_cold_tenants_channels_offline(&mut self) -> Result<()> {
        let statuses = self.lsp_call(LspServiceMessage::ListTenants)?;
        for status in &statuses {
            assert_cold_tenants_channels_offline(status)?;
        }
        Ok(())
    }
    /// Regression for LSP-01: a malicious co-hosted tenant registering the same `payment_hash`
    /// and holding a buffered (or already-settled) delivery must NOT block a victim tenant's
    /// delivery for the same `payment_hash`.
    pub(super) fn lsp_cross_tenant_delivery_isolation(&mut self) -> Result<()> {
        const PUBLIC_PAYER_B: usize = 2;
        let lsp_node = self.lsp_node()?;
        self.start_lsp_watchtower()?;
        let _edge_a = self.open_between(
            PUBLIC_PAYER_A,
            lsp_node,
            FUNDING_AMOUNT,
            0,
            true,
            OpeningFault::None,
        )?;
        let _edge_b = self.open_between(
            PUBLIC_PAYER_B,
            lsp_node,
            FUNDING_AMOUNT,
            0,
            true,
            OpeningFault::None,
        )?;
        self.wait_trampoline_ready(PUBLIC_PAYER_A, lsp_node)?;
        self.wait_trampoline_ready(PUBLIC_PAYER_B, lsp_node)?;

        self.wait_wallet_online(0)?;
        self.wait_wallet_online(1)?;
        let victim_id = self.wallet_call(0, |reply| WalletCommand::Register { reply })?;
        let attacker_id = self.wallet_call(1, |reply| WalletCommand::Register { reply })?;
        let victim_ch = self.wallet_call(0, |reply| WalletCommand::OpenChannel {
            funding_amount: TENANT_FUNDING_AMOUNT,
            reply,
        })?;
        let attacker_ch = self.wallet_call(1, |reply| WalletCommand::OpenChannel {
            funding_amount: TENANT_FUNDING_AMOUNT,
            reply,
        })?;
        self.wait_tenant_channel_online(&victim_id, victim_ch)?;
        self.wait_tenant_channel_online(&attacker_id, attacker_ch)?;

        // Phase 1 (active buffered delivery collision):
        // Victim Tenant A and Attacker Tenant B both register hold invoices for the same hash H1.
        let pre1 = Hash256::from([0x71; 32]);
        let hash1: Hash256 = HashAlgorithm::CkbHash.hash(pre1).into();
        let victim_inv1 = self.wallet_call(0, |reply| WalletCommand::CreateHoldInvoice {
            amount: 1_000 * 100_000_000,
            payment_hash: hash1,
            preimage: pre1,
            reply,
        })?;
        let attacker_inv1 = self.wallet_call(1, |reply| WalletCommand::CreateHoldInvoice {
            amount: 1,
            payment_hash: hash1,
            preimage: pre1,
            reply,
        })?;

        // Attacker Tenant B goes offline and receives a 1-shannon trampoline payment -> Deferred.
        self.wait_tenant_idle(&attacker_id)?;
        self.runtime.crash_wallet(1);
        self.evict_tenant_when_idle(&attacker_id)?;

        let sent_b1 = self.pay(
            PUBLIC_PAYER_B,
            SendPaymentCommand {
                invoice: Some(attacker_inv1.invoice_address),
                ..Default::default()
            },
        )?;
        ensure!(sent_b1 == hash1);
        self.until(
            "LSP buffers attacker Tenant B 1-shannon delivery as Deferred",
            |s| {
                let store = s.runtime.store(lsp_node)?;
                let lsp_store = store.namespaced(NodeNamespace::lsp_metadata());
                let list =
                    fnn::lsp::LspPaymentDeliveryStore::list_lsp_payment_deliveries_by_payment_hash(
                        &lsp_store, &hash1,
                    )
                    .unwrap_or_default();
                Ok(list.into_iter().find(|d| {
                    d.tenant_id == attacker_id
                        && matches!(d.status, LspPaymentDeliveryStatus::Deferred)
                }))
            },
        )?;

        // Now legitimate Public Payer A pays Victim Tenant A's invoice for the SAME hash1.
        let sent_a1 = self.pay(
            PUBLIC_PAYER_A,
            SendPaymentCommand {
                invoice: Some(victim_inv1.invoice_address),
                ..Default::default()
            },
        )?;
        ensure!(sent_a1 == hash1);

        // Victim MUST receive the payment (not be rejected by attacker's active delivery!).
        self.until(
            "victim Tenant A receives hold invoice despite attacker active delivery for same hash",
            |s| {
                if s.runtime.payment_status(PUBLIC_PAYER_A, hash1) == Some(PaymentStatus::Failed) {
                    anyhow::bail!(
                        "LSP-01 VIOLATION: victim Tenant A payment for {hash1} was rejected/failed while attacker Tenant B held a buffered delivery"
                    );
                }
                let status = s
                    .wallet_invoice_status_from_store(&victim_id, hash1)
                    .unwrap_or(None);
                Ok((status == Some(CkbInvoiceStatus::Received)).then_some(()))
            },
        )?;
        self.wallet_call(0, |reply| WalletCommand::SettleInvoice {
            payment_hash: hash1,
            preimage: pre1,
            reply,
        })?;
        self.until("victim Tenant A payment succeeds", |s| {
            let payer_ok =
                s.runtime.payment_status(PUBLIC_PAYER_A, hash1) == Some(PaymentStatus::Success);
            let inv_ok = s
                .wallet_invoice_status_from_store(&victim_id, hash1)
                .unwrap_or(None)
                == Some(CkbInvoiceStatus::Paid);
            Ok((payer_ok && inv_ok).then_some(()))
        })?;

        // Let attacker's buffered delivery expire cleanly so channels stay clean.
        let attacker_deadline = {
            let store = self.runtime.store(lsp_node)?;
            let lsp_store = store.namespaced(NodeNamespace::lsp_metadata());
            fnn::lsp::LspPaymentDeliveryStore::list_lsp_payment_deliveries_by_payment_hash(
                &lsp_store, &hash1,
            )
            .unwrap_or_default()
            .into_iter()
            .find(|d| d.tenant_id == attacker_id)
            .map(|d| d.buffer_deadline)
            .context("missing attacker delivery for hash1")?
        };
        self.advance_clock_past(attacker_deadline);
        self.until("attacker buffered delivery expires cleanly", |s| {
            Ok(
                (s.runtime.payment_status(PUBLIC_PAYER_B, hash1) == Some(PaymentStatus::Failed))
                    .then_some(()),
            )
        })?;

        // Phase 2 (settled delivery collision):
        // Attacker returns online, settles a 1-shannon delivery for H2 first -> Succeeded.
        // Victim Tenant A MUST still be able to receive and settle a delivery for H2.
        self.runtime.restart_wallet(1);
        self.wait_wallet_online(1)?;
        let _ =
            self.lsp_call(|reply| LspServiceMessage::EnsureTenant(attacker_id.clone(), reply))?;
        self.wait_tenant_channel_online(&attacker_id, attacker_ch)?;

        let pre2 = Hash256::from([0x72; 32]);
        let hash2: Hash256 = HashAlgorithm::CkbHash.hash(pre2).into();
        let victim_inv2 = self.wallet_call(0, |reply| WalletCommand::CreateHoldInvoice {
            amount: 1_000 * 100_000_000,
            payment_hash: hash2,
            preimage: pre2,
            reply,
        })?;
        let attacker_inv2 = self.wallet_call(1, |reply| WalletCommand::CreateHoldInvoice {
            amount: 1,
            payment_hash: hash2,
            preimage: pre2,
            reply,
        })?;

        let _ = self.pay(
            PUBLIC_PAYER_B,
            SendPaymentCommand {
                invoice: Some(attacker_inv2.invoice_address),
                ..Default::default()
            },
        )?;
        self.until("attacker receives hash2", |s| {
            let status = s
                .wallet_invoice_status_from_store(&attacker_id, hash2)
                .unwrap_or(None);
            Ok((status == Some(CkbInvoiceStatus::Received)).then_some(()))
        })?;
        self.wallet_call(1, |reply| WalletCommand::SettleInvoice {
            payment_hash: hash2,
            preimage: pre2,
            reply,
        })?;
        self.until("attacker hash2 delivery succeeds", |s| {
            Ok(
                (s.runtime.payment_status(PUBLIC_PAYER_B, hash2) == Some(PaymentStatus::Success))
                    .then_some(()),
            )
        })?;

        // Now pay victim's invoice for the same hash2.
        let _ = self.pay(
            PUBLIC_PAYER_A,
            SendPaymentCommand {
                invoice: Some(victim_inv2.invoice_address),
                ..Default::default()
            },
        )?;
        self.until(
            "victim Tenant A receives hash2 despite attacker already settling hash2",
            |s| {
                if s.runtime.payment_status(PUBLIC_PAYER_A, hash2) == Some(PaymentStatus::Failed) {
                    anyhow::bail!(
                        "LSP-01 VIOLATION: victim Tenant A payment for {hash2} was rejected after attacker Tenant B settled the same hash"
                    );
                }
                let status = s
                    .wallet_invoice_status_from_store(&victim_id, hash2)
                    .unwrap_or(None);
                Ok((status == Some(CkbInvoiceStatus::Received)).then_some(()))
            },
        )?;
        self.wallet_call(0, |reply| WalletCommand::SettleInvoice {
            payment_hash: hash2,
            preimage: pre2,
            reply,
        })?;
        self.until("victim Tenant A hash2 succeeds", |s| {
            let payer_ok =
                s.runtime.payment_status(PUBLIC_PAYER_A, hash2) == Some(PaymentStatus::Success);
            let inv_ok = s
                .wallet_invoice_status_from_store(&victim_id, hash2)
                .unwrap_or(None)
                == Some(CkbInvoiceStatus::Paid);
            Ok((payer_ok && inv_ok).then_some(()))
        })?;

        self.coverage.hit("lsp_cross_tenant_delivery_isolation");
        self.runtime
            .note(format_args!("lsp_cross_tenant_delivery_isolation passed"));
        Ok(())
    }

    /// Regression for LSP-02: when `max_active_tenants` (2 in this fixture) is filled with idle
    /// tenants, activating a cold tenant (via RPC or incoming payment wakeup) must automatically
    /// evict the least-recently-used idle tenant instead of locking out cold tenants, while never
    /// evicting a busy tenant that holds an active TLC or pending hosted delivery.
    pub(super) fn lsp_active_tenant_lru_eviction(&mut self) -> Result<()> {
        let lsp_node = self.lsp_node()?;
        self.start_lsp_watchtower()?;
        let edge = self.open_between(
            PUBLIC_PAYER_A,
            lsp_node,
            FUNDING_AMOUNT,
            0,
            true,
            OpeningFault::None,
        )?;
        self.wait_trampoline_ready(PUBLIC_PAYER_A, lsp_node)?;

        for w in 0..3 {
            self.wait_wallet_online(w)?;
        }

        // Fill both active slots (max_active_tenants = 2) with idle tenants t0 and t1.
        let t0 = self.wallet_call(0, |reply| WalletCommand::Register { reply })?;
        let ch0 = self.wallet_call(0, |reply| WalletCommand::OpenChannel {
            funding_amount: TENANT_FUNDING_AMOUNT,
            reply,
        })?;
        self.wait_tenant_channel_online(&t0, ch0)?;

        let t1 = self.wallet_call(1, |reply| WalletCommand::Register { reply })?;
        let ch1 = self.wallet_call(1, |reply| WalletCommand::OpenChannel {
            funding_amount: TENANT_FUNDING_AMOUNT,
            reply,
        })?;
        self.wait_tenant_channel_online(&t1, ch1)?;

        self.wait_tenant_idle(&t0)?;
        self.wait_tenant_idle(&t1)?;

        // Phase 1: Cold tenant t2 registers and opens a channel while t0 and t1 fill all active
        // slots. Automatic LRU eviction must evict idle t0 (oldest) and allow t2 to activate.
        let t2 = self.wallet_call(2, |reply| WalletCommand::Register { reply })?;
        let ch2 = self
            .wallet_call(2, |reply| WalletCommand::OpenChannel {
                funding_amount: TENANT_FUNDING_AMOUNT,
                reply,
            })
            .context(
                "LSP-02 VIOLATION: cold tenant t2 locked out while active slots held only idle tenants",
            )?;
        self.wait_tenant_channel_online(&t2, ch2)?;
        self.wait_tenant_idle(&t2)?;

        let statuses = self.lsp_call(LspServiceMessage::ListTenants)?;
        for status in &statuses {
            assert_cold_tenants_channels_offline(status)?;
        }
        let is_active = |id: &TenantId| {
            statuses
                .iter()
                .find(|s| &s.record.tenant_id == id)
                .is_some_and(|s| s.runtime_status == fnn::lsp::TenantRuntimeStatus::Active)
        };
        ensure!(
            !is_active(&t0) && is_active(&t1) && is_active(&t2),
            "expected LRU idle t0 to be evicted leaving t1 & t2 active; got {:?}",
            statuses
        );

        // Phase 2: Cold tenant t0 creates an invoice (auto-evicting LRU t1), then gets evicted
        // itself when t2 is touched and t1 re-activates; then receives a buffered incoming payment
        // and wakes up without manual eviction.
        let pre1 = Hash256::from([0x81; 32]);
        let hash1: Hash256 = HashAlgorithm::CkbHash.hash(pre1).into();
        let inv0 = self.wallet_call(0, |reply| WalletCommand::CreateHoldInvoice {
            amount: 500 * 100_000_000,
            payment_hash: hash1,
            preimage: pre1,
            reply,
        })?;
        self.wait_tenant_idle(&t0)?;

        // Touch t2 so t0 is LRU, then activate t1 -> t0 becomes cold.
        let _ = self.lsp_call(|reply| LspServiceMessage::EnsureTenant(t2.clone(), reply))?;
        let _ = self.lsp_call(|reply| LspServiceMessage::EnsureTenant(t1.clone(), reply))?;
        self.wait_tenant_idle(&t1)?;
        self.wait_tenant_idle(&t2)?;

        let sent1 = self.pay(
            PUBLIC_PAYER_A,
            SendPaymentCommand {
                invoice: Some(inv0.invoice_address),
                ..Default::default()
            },
        )?;
        ensure!(sent1 == hash1);
        self.until("cold t0 incoming payment buffered as Deferred", |s| {
            Ok(s.lsp_delivery_now(hash1)
                .filter(|d| matches!(d.status, LspPaymentDeliveryStatus::Deferred)))
        })?;

        // Wake cold t0 directly without manual eviction; LRU idle t2 is evicted automatically.
        let _ = self
            .lsp_call(|reply| LspServiceMessage::EnsureTenant(t0.clone(), reply))
            .context("LSP-02 VIOLATION: cold tenant t0 failed to wake for buffered payment")?;
        self.wait_tenant_channel_online(&t0, ch0)?;
        self.until("woken t0 receives buffered hold invoice", |s| {
            Ok((s
                .wallet_invoice_status_from_store(&t0, hash1)
                .unwrap_or(None)
                == Some(CkbInvoiceStatus::Received))
            .then_some(()))
        })?;
        self.wallet_call(0, |reply| WalletCommand::SettleInvoice {
            payment_hash: hash1,
            preimage: pre1,
            reply,
        })?;
        self.until("t0 buffered payment succeeds", |s| {
            Ok(
                (s.runtime.payment_status(PUBLIC_PAYER_A, hash1) == Some(PaymentStatus::Success))
                    .then_some(()),
            )
        })?;

        // Phase 3: Busy tenant safety — keep t0 busy with an unsettled hold TLC (older than t1),
        // then activate cold t2. LRU eviction MUST skip busy t0 and evict idle t1 instead.
        let pre2 = Hash256::from([0x82; 32]);
        let hash2: Hash256 = HashAlgorithm::CkbHash.hash(pre2).into();
        let inv0_busy = self.wallet_call(0, |reply| WalletCommand::CreateHoldInvoice {
            amount: 500 * 100_000_000,
            payment_hash: hash2,
            preimage: pre2,
            reply,
        })?;
        let _ = self.pay(
            PUBLIC_PAYER_A,
            SendPaymentCommand {
                invoice: Some(inv0_busy.invoice_address),
                ..Default::default()
            },
        )?;
        self.until("t0 receives hold invoice and holds active TLC", |s| {
            Ok((s
                .wallet_invoice_status_from_store(&t0, hash2)
                .unwrap_or(None)
                == Some(CkbInvoiceStatus::Received))
            .then_some(()))
        })?;
        // Touch t1 so t0 is strictly older in LRU order than idle t1.
        let _ = self.lsp_call(|reply| LspServiceMessage::EnsureTenant(t1.clone(), reply))?;
        self.wait_tenant_idle(&t1)?;

        // Activate cold t2 -> must skip busy t0 and evict idle t1!
        let _ = self.lsp_call(|reply| LspServiceMessage::EnsureTenant(t2.clone(), reply))?;
        let statuses_after = self.lsp_call(LspServiceMessage::ListTenants)?;
        for status in &statuses_after {
            assert_cold_tenants_channels_offline(status)?;
        }
        let active_after = |id: &TenantId| {
            statuses_after
                .iter()
                .find(|s| &s.record.tenant_id == id)
                .is_some_and(|s| s.runtime_status == fnn::lsp::TenantRuntimeStatus::Active)
        };
        ensure!(
            active_after(&t0) && !active_after(&t1) && active_after(&t2),
            "expected busy t0 to be preserved and idle t1 to be evicted when t2 activated; got {:?}",
            statuses_after
        );

        // Settle t0's hold invoice cleanly.
        self.wallet_call(0, |reply| WalletCommand::SettleInvoice {
            payment_hash: hash2,
            preimage: pre2,
            reply,
        })?;
        self.until("t0 busy-protected payment succeeds", |s| {
            Ok(
                (s.runtime.payment_status(PUBLIC_PAYER_A, hash2) == Some(PaymentStatus::Success))
                    .then_some(()),
            )
        })?;
        self.wait_tenant_idle(&t0)?;
        self.until("public payer edge TLCs drained", |s| {
            let drained = s
                .runtime
                .channel(PUBLIC_PAYER_A, &edge.channel)
                .is_some_and(|ch| ch.tlc_state.offered_tlcs.tlcs.is_empty());
            Ok(drained.then_some(()))
        })?;

        // Phase 4 (#9) & Phase 5 (#10): Runtime RPC lease protection across async yield and
        // hosted tenant failed-opening half-crash cleanup -> restart -> ensure_idle().
        self.probe_lsp_runtime_lease_and_failed_opening_recovery(&[
            t0.clone(),
            t1.clone(),
            t2.clone(),
        ])?;

        self.coverage.hit("lsp_active_tenant_lru_eviction");
        self.runtime
            .note(format_args!("lsp_active_tenant_lru_eviction passed"));
        Ok(())
    }

    /// Reusable DST probe for PR #1798 #9 (LSP runtime lease blocks mid-RPC eviction across async
    /// yields until dropped) and #10 (hosted tenant funding-abort half-crash with
    /// `ChannelOpeningStatus::Failed` + non-closed actor state + unterminated opening recovers on
    /// restart so the tenant can `ensure_idle()`).
    pub(super) fn probe_lsp_runtime_lease_and_failed_opening_recovery(
        &mut self,
        tenant_ids: &[TenantId],
    ) -> Result<()> {
        use ckb_types::packed::Script;
        use fnn::fiber::channel::{
            ChannelActorStateStore, ChannelOpenRecordStore, TenantChannelOpening,
        };
        use fnn::fiber::network::OpenChannelWithExternalFundingCommand;
        use fnn::fiber_types::{ChannelOpenRecord, NegotiatingFundingFlags};

        let Some(t0) = tenant_ids.first().cloned() else {
            return Ok(());
        };
        let lsp_node = self.lsp_node()?;

        // --- Part 1 (#9): HostedTenantRpcContext runtime lease blocks mid-RPC eviction ---
        let _ = self.lsp_call(|reply| LspServiceMessage::EnsureTenant(t0.clone(), reply))?;
        self.wait_tenant_idle(&t0)?;
        let leased_ctx =
            self.lsp_call(|reply| LspServiceMessage::GetTenantRpcContext(t0.clone(), reply))?;

        // Yield across multiple simulation ticks while holding the RPC context lease.
        for _ in 0..5 {
            self.step()?;
        }

        // Direct eviction MUST fail while the lease is held.
        let evict_while_leased =
            self.lsp_call_raw(|reply| LspServiceMessage::EvictTenant(t0.clone(), reply))?;
        ensure!(
            evict_while_leased.is_err(),
            "PR #1798 #9: EvictTenant succeeded while HostedTenantRpcContext lease was still held!"
        );

        // If we have >= 3 tenants (with max_active_tenants = tenant_ids.len() - 1), hold leases
        // on ALL `max_active_tenants` active slots (`t0` + `tenant_ids[2..]`) and verify cold `t1`
        // arriving at capacity cannot evict any leased tenant mid-RPC.
        if tenant_ids.len() >= 3 {
            let t1 = tenant_ids[1].clone();
            let mut extra_leases = Vec::new();
            for extra_id in &tenant_ids[2..] {
                let _ = self.lsp_call(|reply| LspServiceMessage::EnsureTenant(extra_id.clone(), reply))?;
                self.wait_tenant_idle(extra_id)?;
                let ctx = self
                    .lsp_call(|reply| LspServiceMessage::GetTenantRpcContext(extra_id.clone(), reply))?;
                extra_leases.push(ctx);
            }
            for _ in 0..5 {
                self.step()?;
            }
            let ensure_t1_blocked =
                self.lsp_call_raw(|reply| LspServiceMessage::EnsureTenant(t1.clone(), reply))?;
            ensure!(
                ensure_t1_blocked.is_err(),
                "PR #1798 #9: EnsureTenant({t1}) evicted a tenant holding an active HostedTenantRpcContext lease!"
            );
            // Release ONE extra tenant's lease while keeping t0's lease: t1 must now activate by
            // evicting the unleased tenant, leaving leased t0 Active!
            let _ = extra_leases.pop();
            let _ = self.lsp_call(|reply| LspServiceMessage::EnsureTenant(t1.clone(), reply))?;
            let statuses = self.lsp_call(LspServiceMessage::ListTenants)?;
            let t0_active = statuses.iter().any(|s| {
                s.record.tenant_id == t0
                    && s.runtime_status == fnn::lsp::TenantRuntimeStatus::Active
            });
            ensure!(
                t0_active,
                "PR #1798 #9: leased tenant {t0} was evicted when cold tenant {t1} activated!"
            );
            drop(extra_leases);
        }

        // Drop the lease: now t0 can be evicted cleanly!
        drop(leased_ctx);
        for _ in 0..3 {
            self.step()?;
        }
        let _ = self
            .lsp_call(|reply| LspServiceMessage::EvictTenant(t0.clone(), reply))
            .context("PR #1798 #9: EvictTenant should succeed after HostedTenantRpcContext lease is dropped")?;
        self.coverage
            .hit("lsp_runtime_lease_blocks_mid_rpc_eviction");

        // --- Part 2 (#10): Funding-abort half-crash -> restart -> ensure_idle() ---
        // Tenant t0 is now Cold. Persist a non-closed ChannelActorState + Failed ChannelOpenRecord
        // + unterminated TenantChannelOpening into t0's namespaced store, then restart t0.
        let tenant_store = self
            .runtime
            .store(lsp_node)?
            .namespaced(NodeNamespace::hosted_tenant(t0.as_str()));
        if let Some(mut sample_ch) = tenant_store.get_all_channel_states().into_iter().next() {
            let synthetic_ch_id = Hash256::from([0xF1; 32]);
            sample_ch.id = synthetic_ch_id;
            sample_ch.state =
                ChannelState::NegotiatingFunding(NegotiatingFundingFlags::THEIR_INIT_SENT);
            sample_ch.signing_context.v2_allocations.clear();
            sample_ch.session.own.channel_id = synthetic_ch_id;
            sample_ch.session.own_retired.clear();
            sample_ch.session.outgoing = None;
            sample_ch.session.incoming = None;
            sample_ch.session.closing = None;
            sample_ch.session.last_ack = None;
            sample_ch.session.remote_number = 0;
            let remote_pubkey = sample_ch.remote_pubkey;
            tenant_store.insert_channel_actor_state(sample_ch);

            let mut open_record =
                ChannelOpenRecord::new(synthetic_ch_id, remote_pubkey, TENANT_FUNDING_AMOUNT);
            open_record.fail("simulated half-crash before Closed(FUNDING_ABORTED)".to_string());
            tenant_store.insert_channel_open_record(open_record);

            tenant_store.put_tenant_channel_opening(TenantChannelOpening {
                channel_id: synthetic_ch_id,
                command: OpenChannelWithExternalFundingCommand {
                    pubkey: remote_pubkey,
                    funding_amount: TENANT_FUNDING_AMOUNT,
                    public: false,
                    shutdown_script: Script::default(),
                    funding_lock_script: Script::default(),
                    funding_lock_script_cell_deps: vec![],
                    funding_udt_type_script: None,
                    commitment_fee_rate: None,
                    commitment_delay_epoch: None,
                    funding_fee_rate: None,
                    tlc_expiry_delta: None,
                    tlc_min_value: None,
                    tlc_fee_proportional_millionths: None,
                    max_tlc_value_in_flight: None,
                    max_tlc_number_in_flight: None,
                    external_channel_signer: None,
                },
                result: None,
                terminated: false,
            });

            // Restart t0: startup recovery must clean up both the non-closed actor state and the
            // unterminated TenantChannelOpening so t0 can become idle and evict cleanly.
            let _ = self.lsp_call(|reply| LspServiceMessage::EnsureTenant(t0.clone(), reply))?;
            self.until(
                "PR #1798 #10: tenant startup recovery cleans up failed half-crash opening",
                |_| {
                    let ch_gone = tenant_store
                        .get_channel_actor_state(&synthetic_ch_id)
                        .is_none();
                    let opening_gone = tenant_store
                        .get_tenant_channel_opening(&synthetic_ch_id)
                        .is_none();
                    Ok((ch_gone && opening_gone).then_some(()))
                },
            )?;
            self.wait_tenant_idle(&t0)?;
            let _ = self
                .lsp_call(|reply| LspServiceMessage::EvictTenant(t0.clone(), reply))
                .context("PR #1798 #10: tenant failed to ensure_idle/evict after failed-opening half-crash recovery")?;
            // Leave t0 active again if callers expect tenants online.
            let _ = self.lsp_call(|reply| LspServiceMessage::EnsureTenant(t0, reply))?;
            self.coverage
                .hit("hosted_tenant_failed_opening_half_crash_idle");
        }

        Ok(())
    }

    /// PR #1798 Issue #8: when `TenantSupervisor::ensure_evicting_idle` evicts an idle tenant
    /// (Tenant A) and then `factory.start` fails for the replacement tenant (Tenant B),
    /// `LspService` must still clear Tenant A's `ready_tenants` entry so `ListTenants` /
    /// tenant status never reports Tenant A as `Cold` while its channel is still `online == true`.
    pub(super) fn lsp_eviction_start_failure(&mut self) -> Result<()> {
        let lsp_node = self.lsp_node()?;
        self.start_lsp_watchtower()?;

        self.wait_wallet_online(0)?;
        self.wait_wallet_online(1)?;

        // Register Tenant A and open a channel so Tenant A occupies the sole active slot
        // (`max_active_tenants = 1`) and reports `Active` with `online == true`.
        let tenant_a = self.wallet_call(0, |reply| WalletCommand::Register { reply })?;
        let ch_a = self.wallet_call(0, |reply| WalletCommand::OpenChannel {
            funding_amount: TENANT_FUNDING_AMOUNT,
            reply,
        })?;
        self.wait_tenant_channel_online(&tenant_a, ch_a)?;
        self.wait_tenant_idle(&tenant_a)?;

        let statuses_before = self.lsp_call(LspServiceMessage::ListTenants)?;
        let status_a_before = statuses_before
            .iter()
            .find(|s| s.record.tenant_id == tenant_a)
            .context("Tenant A missing from ListTenants before eviction")?;
        ensure!(
            status_a_before.runtime_status == fnn::lsp::TenantRuntimeStatus::Active,
            "expected Tenant A to be Active before eviction, got {:?}",
            status_a_before.runtime_status
        );
        ensure!(
            status_a_before
                .channels
                .iter()
                .any(|c| c.channel.channel_id == ch_a && c.online),
            "expected Tenant A channel {ch_a} to be online before eviction, got {:?}",
            status_a_before.channels
        );

        // Register Tenant B (provisioned on disk, still Cold).
        let tenant_b = self.wallet_call(1, |reply| WalletCommand::Register { reply })?;

        // Corrupt Tenant B's persisted secret key file so `FiberTenantRuntimeFactory::start`
        // fails after `TenantSupervisor::ensure_evicting_idle` has already stopped and evicted
        // idle Tenant A.
        let sim_root = self
            .runtime
            .wallet_dirs
            .first()
            .and_then(|p| p.parent())
            .context("missing simulation root directory")?;
        let tenant_b_sk = sim_root
            .join(NAMES[lsp_node])
            .join("lsp")
            .join("tenants")
            .join(tenant_b.as_str())
            .join("sk");
        ensure!(
            tenant_b_sk.exists(),
            "expected provisioned Tenant B key file at {}",
            tenant_b_sk.display()
        );
        let original_sk = std::fs::read(&tenant_b_sk)
            .with_context(|| format!("read Tenant B key file {}", tenant_b_sk.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tenant_b_sk, std::fs::Permissions::from_mode(0o600))
                .with_context(|| {
                    format!("make Tenant B key file writable {}", tenant_b_sk.display())
                })?;
        }
        std::fs::write(&tenant_b_sk, b"corrupted-tenant-b-secret-key")
            .with_context(|| format!("corrupt Tenant B key file {}", tenant_b_sk.display()))?;

        // Trigger activation of Tenant B and immediately query ListTenants back-to-back in
        // LspService's mailbox before stepping the simulation: Tenant A is evicted, Tenant B
        // fails to start, and ListTenants observes the immediate post-failure state before any
        // asynchronous TenantChannelOffline arrives from the torn-down bridge.
        let lsp_actor = self.runtime.lsp_actor()?;
        let (activate_tx, mut activate_rx) = oneshot::channel();
        let (list_tx, mut list_rx) = oneshot::channel();
        lsp_actor
            .send_message(LspServiceMessage::EnsureTenant(
                tenant_b.clone(),
                activate_tx.into(),
            ))
            .map_err(|err| anyhow!("send EnsureTenant(Tenant B): {err}"))?;
        lsp_actor
            .send_message(LspServiceMessage::ListTenants(list_tx.into()))
            .map_err(|err| anyhow!("send ListTenants after failed EnsureTenant: {err}"))?;

        let activate_res = self.until("EnsureTenant(Tenant B) reply", |_| {
            receive(&mut activate_rx)
        })?;
        ensure!(
            activate_res.is_err(),
            "expected EnsureTenant(Tenant B) to fail with corrupted key, got Ok({:?})",
            activate_res
        );

        // Query Tenant A's status: it MUST be Cold AND its channel MUST be offline (`!online`).
        let statuses_after = self
            .until("ListTenants reply right after failed EnsureTenant", |_| {
                receive(&mut list_rx)
            })?
            .map_err(|err| anyhow!(err))?;
        let status_a_after = statuses_after
            .iter()
            .find(|s| s.record.tenant_id == tenant_a)
            .context("Tenant A missing from ListTenants after eviction")?;
        ensure!(
            status_a_after.runtime_status == fnn::lsp::TenantRuntimeStatus::Cold,
            "expected Tenant A to be Cold after eviction, got {:?}",
            status_a_after.runtime_status
        );
        assert_cold_tenants_channels_offline(status_a_after)?;
        for status in &statuses_after {
            assert_cold_tenants_channels_offline(status)?;
        }

        // Restore Tenant B's key file so the workspace stays clean and verify Tenant B can activate.
        std::fs::write(&tenant_b_sk, &original_sk)
            .with_context(|| format!("restore Tenant B key file {}", tenant_b_sk.display()))?;
        let _ = self.lsp_call(|reply| LspServiceMessage::EnsureTenant(tenant_b.clone(), reply))?;
        self.assert_all_cold_tenants_channels_offline()?;

        self.coverage.hit("lsp_eviction_start_failure");
        self.runtime
            .note(format_args!("lsp_eviction_start_failure passed"));
        Ok(())
    }

    /// Regression for RPC-01: a hosted tenant token with `write("watchtower")` must NOT be able
    /// to spoof `RpcContext { node_id: "local", tenant_scoped: false }` via standalone or batch
    /// JSON-RPC notifications to mutate/delete host or cross-tenant watchtower state.
    pub(super) fn rpc_watchtower_notify_spoofing(&mut self) -> Result<()> {
        use fnn::fiber_types::NodeId;
        use fnn::watchtower::WatchtowerStore;
        use serde_json::json;

        let lsp_node = self.lsp_node()?;
        self.start_lsp_watchtower()?;
        self.wait_wallet_online(0)?;
        self.wait_wallet_online(1)?;
        let _attacker_id = self.wallet_call(0, |reply| WalletCommand::Register { reply })?;
        let victim_id = self.wallet_call(1, |reply| WalletCommand::Register { reply })?;
        let attacker_token = self
            .wallet_call(0, |reply| WalletCommand::CurrentToken { reply })?
            .context("attacker wallet missing tenant token")?;

        // Seed a host (NodeId::local()) watchtower preimage AND a victim-tenant watchtower preimage.
        let host_preimage = Hash256::from([0xaa; 32]);
        let host_hash: Hash256 = HashAlgorithm::CkbHash.hash(host_preimage).into();
        let victim_preimage = Hash256::from([0xbb; 32]);
        let victim_hash: Hash256 = HashAlgorithm::CkbHash.hash(victim_preimage).into();
        let spoof_preimage = Hash256::from([0xcc; 32]);
        let spoof_hash: Hash256 = HashAlgorithm::CkbHash.hash(spoof_preimage).into();

        let victim_node_id = {
            let store = self.runtime.store(lsp_node)?;
            let lsp_store = store.namespaced(NodeNamespace::lsp_metadata());
            let record = fnn::lsp::TenantRegistryStore::get_tenant(&lsp_store, &victim_id)
                .map_err(|e| anyhow!("get victim tenant: {e}"))?
                .context("victim tenant record missing")?;
            let victim_node = fnn::lsp::tenant_watchtower_node_id(&record.tenant_pubkey);
            store.insert_watch_preimage(NodeId::local(), host_hash, host_preimage);
            store.insert_watch_preimage(victim_node.clone(), victim_hash, victim_preimage);
            victim_node
        };

        // Attack 1: Standalone JSON-RPC notification (no "id") attempting to delete host preimage
        // and inject a spoofed host preimage with `tenant_scoped: false`.
        let local_ctx = fiber_json_types::RpcContext {
            node_id: NodeId::local().to_string(),
            tenant_scoped: false,
        };
        let victim_ctx = fiber_json_types::RpcContext {
            node_id: victim_node_id.to_string(),
            tenant_scoped: false,
        };
        let standalone_delete_host = json!({
            "jsonrpc": "2.0",
            "method": "remove_preimage",
            "params": [
                local_ctx,
                fiber_json_types::RemovePreimageParams {
                    payment_hash: host_hash.into(),
                }
            ]
        })
        .to_string();
        let del_resp = self.wallet_call(0, |reply| WalletCommand::RawRpc {
            bearer_token: Some(attacker_token.clone()),
            raw_payload: standalone_delete_host,
            reply,
        })?;
        ensure!(
            del_resp.trim().is_empty()
                || del_resp.trim() == "null"
                || serde_json::from_str::<serde_json::Value>(&del_resp)
                    .ok()
                    .and_then(|v| v.get("error").cloned())
                    .is_some(),
            "RPC-01 VIOLATION: standalone watchtower notification was not rejected: {del_resp:?}"
        );

        let standalone_create_host = json!({
            "jsonrpc": "2.0",
            "method": "create_preimage",
            "params": [
                local_ctx,
                fiber_json_types::CreatePreimageParams {
                    payment_hash: spoof_hash.into(),
                    preimage: spoof_preimage.into(),
                }
            ]
        })
        .to_string();
        let create_resp = self.wallet_call(0, |reply| WalletCommand::RawRpc {
            bearer_token: Some(attacker_token.clone()),
            raw_payload: standalone_create_host,
            reply,
        })?;
        ensure!(
            create_resp.trim().is_empty()
                || create_resp.trim() == "null"
                || serde_json::from_str::<serde_json::Value>(&create_resp)
                    .ok()
                    .and_then(|v| v.get("error").cloned())
                    .is_some(),
            "RPC-01 VIOLATION: standalone create_preimage notification was not rejected: {create_resp:?}"
        );

        // Attack 2: Batch JSON-RPC notification targeting victim tenant's watchtower namespace.
        let batch_delete_victim = json!([
            {
                "jsonrpc": "2.0",
                "method": "remove_preimage",
                "params": [
                    victim_ctx,
                    fiber_json_types::RemovePreimageParams {
                        payment_hash: victim_hash.into(),
                    }
                ]
            }
        ])
        .to_string();
        let batch_resp = self.wallet_call(0, |reply| WalletCommand::RawRpc {
            bearer_token: Some(attacker_token.clone()),
            raw_payload: batch_delete_victim,
            reply,
        })?;
        ensure!(
            batch_resp.trim().is_empty()
                || batch_resp.trim() == "null"
                || serde_json::from_str::<serde_json::Value>(&batch_resp)
                    .ok()
                    .and_then(|v| v.get("error").cloned())
                    .is_some(),
            "RPC-01 VIOLATION: batch watchtower notification was not rejected: {batch_resp:?}"
        );

        // Verify host and victim watchtower preimages were NOT deleted and spoofed preimage was NOT created.
        let store = self.runtime.store(lsp_node)?;
        ensure!(
            store.get_watch_preimage(&NodeId::local(), &host_hash) == Some(host_preimage),
            "RPC-01 VIOLATION: tenant notification deleted host NodeId::local() watchtower preimage"
        );
        ensure!(
            store
                .get_watch_preimage(&NodeId::local(), &spoof_hash)
                .is_none(),
            "RPC-01 VIOLATION: tenant notification created spoofed preimage in host NodeId::local() namespace"
        );
        ensure!(
            store.get_watch_preimage(&victim_node_id, &victim_hash) == Some(victim_preimage),
            "RPC-01 VIOLATION: tenant batch notification deleted victim tenant watchtower preimage"
        );

        // Attack 3: Regular JSON-RPC call with spoofed RpcContext in params[0] must also be rejected
        // (middleware overwrites params[0] with server-derived RpcContext).
        let call_spoof_resp: serde_json::Value =
            serde_json::from_str(&self.wallet_call(0, |reply| {
                WalletCommand::RawRpc {
                    bearer_token: Some(attacker_token),
                    raw_payload: json!({
                        "jsonrpc": "2.0",
                        "id": 99,
                        "method": "remove_preimage",
                        "params": [
                            local_ctx,
                            fiber_json_types::RemovePreimageParams {
                                payment_hash: host_hash.into(),
                            }
                        ]
                    })
                    .to_string(),
                    reply,
                }
            })?)?;
        ensure!(
            call_spoof_resp.get("error").is_some(),
            "spoofed RpcContext in regular call should fail parameter deserialization: {call_spoof_resp}"
        );
        ensure!(
            store.get_watch_preimage(&NodeId::local(), &host_hash) == Some(host_preimage),
            "regular call with spoofed RpcContext unexpectedly deleted host preimage"
        );

        self.coverage.hit("rpc_watchtower_notify_spoofing_blocked");
        self.runtime
            .note(format_args!("rpc_watchtower_notify_spoofing passed"));
        Ok(())
    }

    pub(super) fn lsp_offline_delivery(&mut self) -> Result<()> {
        fnn::simulation::observe_tlc_settlements();
        let lsp_node = self.lsp_node()?;
        self.start_lsp_watchtower()?;
        let _public_edge = self.open_between(
            PUBLIC_PAYER_A,
            lsp_node,
            FUNDING_AMOUNT,
            0,
            true,
            OpeningFault::None,
        )?;
        self.wait_trampoline_ready(PUBLIC_PAYER_A, lsp_node)?;
        self.wait_wallet_online(0)?;

        // Duplicate lsp_register_tenant: copy 1 succeeds, copy 2 is rejected as replayed request_id.
        self.wallet_rpc(0)
            .set_fault(Some(LspRpcFault::DuplicateRequest {
                method: Some("lsp_register_tenant"),
                copies: 2,
                once: true,
            }));
        let tenant_id = self.wallet_call(0, |reply| WalletCommand::Register { reply })?;
        ensure!(
            self.wallet_rpc(0).duplicates_sent() >= 1,
            "duplicate lsp_register_tenant was not exercised"
        );
        let channel_id = self.wallet_call(0, |reply| WalletCommand::OpenChannel {
            funding_amount: TENANT_FUNDING_AMOUNT,
            reply,
        })?;
        self.wait_tenant_channel_online(&tenant_id, channel_id)?;
        self.runtime.note(format_args!(
            "LSP tenant {tenant_id} channel {channel_id} online"
        ));

        // Phase 1: Abrupt wallet crash + tenant eviction -> public payment buffered (Deferred)
        // -> LSP crashes & restarts -> wallet returns -> SDK signs -> duplicate settle_invoice -> Success!
        let pre1 = Hash256::from([0x31; 32]);
        let hash1: Hash256 = HashAlgorithm::CkbHash.hash(pre1).into();
        let inv1 = self.wallet_call(0, |reply| WalletCommand::CreateHoldInvoice {
            amount: 1_000 * 100_000_000,
            payment_hash: hash1,
            preimage: pre1,
            reply,
        })?;
        self.runtime.crash_wallet(0);
        let evicted =
            self.lsp_call(|reply| LspServiceMessage::EvictTenant(tenant_id.clone(), reply))?;
        ensure!(
            evicted.runtime_status == fnn::lsp::TenantRuntimeStatus::Cold,
            "tenant did not become cold after eviction"
        );
        self.runtime
            .note(format_args!("LSP evicted cold tenant {tenant_id}"));

        let sent_hash1 = self.pay(
            PUBLIC_PAYER_A,
            SendPaymentCommand {
                invoice: Some(inv1.invoice_address),
                ..Default::default()
            },
        )?;
        ensure!(sent_hash1 == hash1);
        self.until(
            "LSP buffers payment as Deferred while tenant is offline",
            |s| {
                Ok(s.lsp_delivery_now(hash1)
                    .filter(|d| matches!(d.status, LspPaymentDeliveryStatus::Deferred)))
            },
        )?;
        self.runtime
            .note(format_args!("LSP buffered payment {hash1} as Deferred"));

        // Crash and restart LSP while delivery is Deferred; verify durability and consumed request_id!
        self.runtime.crash(lsp_node);
        for _ in 0..4 {
            self.step()?;
        }
        self.runtime.restart(lsp_node);
        self.wait_lsp_ready()?;
        self.start_lsp_watchtower()?;
        self.until("Public A reconnects to restarted LSP", |s| {
            Ok(s.runtime.link(PUBLIC_PAYER_A, lsp_node).then_some(()))
        })?;
        let after_restart = self
            .lsp_delivery_now(hash1)
            .context("Deferred delivery lost across LSP restart")?;
        ensure!(
            matches!(after_restart.status, LspPaymentDeliveryStatus::Deferred),
            "unexpected status after LSP restart: {:?}",
            after_restart.status
        );
        self.runtime.note(format_args!(
            "LSP preserved Deferred delivery {hash1} across crash/restart"
        ));

        // Restart external SDK wallet from disk; verify replayed registration is STILL rejected post-restart.
        self.runtime.restart_wallet(0);
        self.wait_wallet_online(0)?;
        let replay_err =
            self.wallet_call(0, |reply| WalletCommand::ReplayLastRegistration { reply })?;
        ensure!(
            replay_err != "unexpected_ok",
            "replayed registration request_id was unexpectedly accepted after LSP restart"
        );
        self.runtime.note(format_args!(
            "LSP rejected replayed registration after restart: {replay_err}"
        ));

        // Wake tenant so LSP dispatches buffered payment and SDK signs the private channel update.
        let _ = self.lsp_call(|reply| LspServiceMessage::EnsureTenant(tenant_id.clone(), reply))?;
        self.until(
            "wallet receives buffered hold invoice after returning online",
            |s| {
                let status = s
                    .wallet_invoice_status_from_store(&tenant_id, hash1)
                    .unwrap_or(None);
                Ok((status == Some(CkbInvoiceStatus::Received)).then_some(()))
            },
        )?;

        // Duplicate settle_invoice RPC -> verifies idempotent preimage settlement.
        self.wallet_rpc(0)
            .set_fault(Some(LspRpcFault::DuplicateRequest {
                method: Some("settle_invoice"),
                copies: 2,
                once: true,
            }));
        self.wallet_call(0, |reply| WalletCommand::SettleInvoice {
            payment_hash: hash1,
            preimage: pre1,
            reply,
        })?;
        self.until(
            "buffered payment succeeds on both public payer and LSP",
            |s| {
                let payer_ok =
                    s.runtime.payment_status(PUBLIC_PAYER_A, hash1) == Some(PaymentStatus::Success);
                let delivery_ok = s
                    .lsp_delivery_now(hash1)
                    .is_some_and(|d| matches!(d.status, LspPaymentDeliveryStatus::Succeeded));
                let invoice_ok = s
                    .wallet_invoice_status_from_store(&tenant_id, hash1)
                    .unwrap_or(None)
                    == Some(CkbInvoiceStatus::Paid);
                Ok((payer_ok && delivery_ok && invoice_ok).then_some(()))
            },
        )?;
        self.runtime.note(format_args!(
            "LSP offline buffered payment {hash1} succeeded after restart"
        ));

        // Phase 2: Long offline past buffer_deadline -> delivery expires cleanly without stranding!
        let pre2 = Hash256::from([0x32; 32]);
        let hash2: Hash256 = HashAlgorithm::CkbHash.hash(pre2).into();
        let inv2 = self.wallet_call(0, |reply| WalletCommand::CreateHoldInvoice {
            amount: 800 * 100_000_000,
            payment_hash: hash2,
            preimage: pre2,
            reply,
        })?;
        self.wait_tenant_idle(&tenant_id)?;
        self.runtime.crash_wallet(0);
        // Evict idle cold tenant so p2 buffers while wallet is long offline.
        self.evict_tenant_when_idle(&tenant_id)?;
        let sent_hash2 = self.pay(
            PUBLIC_PAYER_A,
            SendPaymentCommand {
                invoice: Some(inv2.invoice_address),
                ..Default::default()
            },
        )?;
        ensure!(sent_hash2 == hash2);
        let deferred2 = self.until("LSP buffers p2 while wallet is long offline", |s| {
            Ok(s.lsp_delivery_now(hash2)
                .filter(|d| matches!(d.status, LspPaymentDeliveryStatus::Deferred)))
        })?;
        self.advance_clock_past(deferred2.buffer_deadline);
        self.until(
            "long-offline delivery expires and fails upstream payer cleanly",
            |s| {
                let payer_failed =
                    s.runtime.payment_status(PUBLIC_PAYER_A, hash2) == Some(PaymentStatus::Failed);
                let delivery_failed = s
                    .lsp_delivery_now(hash2)
                    .is_some_and(|d| matches!(d.status, LspPaymentDeliveryStatus::Failed { .. }));
                Ok((payer_failed && delivery_failed).then_some(()))
            },
        )?;
        self.runtime.note(format_args!(
            "LSP long-offline buffered payment {hash2} expired cleanly past buffer_deadline"
        ));

        // Bring wallet back online and audit all stores & payment-hash indexes.
        self.runtime.restart_wallet(0);
        self.wait_wallet_online(0)?;
        let inv2_state: GetInvoiceResult =
            self.wallet_call(0, |reply| WalletCommand::GetInvoice {
                payment_hash: hash2,
                reply,
            })?;
        ensure!(
            inv2_state.status != JsonInvoiceStatus::Paid,
            "expired long-offline invoice was marked Paid"
        );

        // Phase 3: Exercise LSP dual-write crash boundaries (LspInvoiceRegistered,
        // LspDispatching, and LspSettlingUpstream), proving durable recovery across abrupt crashes.
        let pre3 = Hash256::from([0x33; 32]);
        let hash3: Hash256 = HashAlgorithm::CkbHash.hash(pre3).into();
        self.coverage.arm("pause:LspInvoiceRegistered");
        let inv_pause = super::faults::Fault::ProtocolPause {
            node: lsp_node,
            channel: hash3,
            point: super::faults::ProtocolPoint::LspInvoiceRegistered,
            preceding_hits: 0,
        }
        .inject(&mut self.runtime)?;
        let (inv3_tx, mut inv3_rx) = oneshot::channel();
        self.runtime.wallets.borrow()[0]
            .commands
            .as_ref()
            .context("SDK-0 offline")?
            .send(WalletCommand::CreateHoldInvoice {
                amount: 600 * 100_000_000,
                payment_hash: hash3,
                preimage: pre3,
                reply: inv3_tx,
            })
            .map_err(|_| anyhow!("SDK-0 closed"))?;
        self.until("LSP hits LspInvoiceRegistered dual-write boundary", |s| {
            Ok(inv_pause.hit(&s.runtime).then_some(()))
        })?;
        self.coverage.record_fired("pause:LspInvoiceRegistered", 1);
        // Crash LSP strictly AFTER RegisterInvoice committed to lsp_metadata and BEFORE
        // insert_built_invoice wrote the tenant invoice, creating the torn dual-write state.
        self.runtime.crash(lsp_node);
        inv_pause.heal(&mut self.runtime);
        for _ in 0..4 {
            self.step()?;
        }
        self.runtime.restart(lsp_node);
        self.wait_lsp_ready()?;
        self.start_lsp_watchtower()?;
        self.until(
            "Public A reconnects after LspInvoiceRegistered crash",
            |s| Ok(s.runtime.link(PUBLIC_PAYER_A, lsp_node).then_some(())),
        )?;
        // Wait for the interrupted first CreateHoldInvoice RPC to observe the crash failure.
        let interrupted = self.until(
            "interrupted CreateHoldInvoice reports LSP crash failure",
            |_| match inv3_rx.try_recv() {
                Ok(Ok(_)) => anyhow::bail!(
                    "interrupted CreateHoldInvoice unexpectedly succeeded across crash"
                ),
                Ok(Err(_)) | Err(oneshot::error::TryRecvError::Closed) => Ok(Some(())),
                Err(oneshot::error::TryRecvError::Empty) => Ok(None),
            },
        );
        interrupted?;
        ensure!(
            self.wallet_invoice_status_from_store(&tenant_id, hash3)?
                .is_none(),
            "torn LspInvoiceRegistered crash should leave tenant store without hash3 before retry"
        );
        // Retry with identical terms: exercises LspInvoiceRegistration::matches_retry and finishes
        // persisting the tenant invoice cleanly.
        let inv3 = self.wallet_call(0, |reply| WalletCommand::CreateHoldInvoice {
            amount: 600 * 100_000_000,
            payment_hash: hash3,
            preimage: pre3,
            reply,
        })?;
        ensure!(
            self.wallet_invoice_status_from_store(&tenant_id, hash3)?
                == Some(CkbInvoiceStatus::Open),
            "retried CreateHoldInvoice did not recover torn LspInvoiceRegistered state"
        );

        self.coverage.arm("pause:LspDispatching");
        let dispatch_pause = super::faults::Fault::ProtocolPause {
            node: lsp_node,
            channel: hash3,
            point: super::faults::ProtocolPoint::LspDispatching,
            preceding_hits: 0,
        }
        .inject(&mut self.runtime)?;
        let sent_hash3 = self.pay(
            PUBLIC_PAYER_A,
            SendPaymentCommand {
                invoice: Some(inv3.invoice_address),
                ..Default::default()
            },
        )?;
        ensure!(sent_hash3 == hash3);
        self.until("LSP hits LspDispatching dual-write boundary", |s| {
            Ok(dispatch_pause.hit(&s.runtime).then_some(()))
        })?;
        self.coverage.record_fired("pause:LspDispatching", 1);
        self.runtime.crash(lsp_node);
        dispatch_pause.heal(&mut self.runtime);
        for _ in 0..4 {
            self.step()?;
        }
        self.runtime.restart(lsp_node);
        self.wait_lsp_ready()?;
        self.start_lsp_watchtower()?;
        self.until("Public A reconnects after LspDispatching crash", |s| {
            Ok(s.runtime.link(PUBLIC_PAYER_A, lsp_node).then_some(()))
        })?;
        let _ = self.lsp_call(|reply| LspServiceMessage::EnsureTenant(tenant_id.clone(), reply))?;
        self.until(
            "wallet receives hold invoice 3 after LspDispatching crash recovery",
            |s| {
                Ok((s
                    .wallet_invoice_status_from_store(&tenant_id, hash3)
                    .unwrap_or(None)
                    == Some(CkbInvoiceStatus::Received))
                .then_some(()))
            },
        )?;

        self.coverage.arm("pause:LspSettlingUpstream");
        let settle_pause = super::faults::Fault::ProtocolPause {
            node: lsp_node,
            channel: hash3,
            point: super::faults::ProtocolPoint::LspSettlingUpstream,
            preceding_hits: 0,
        }
        .inject(&mut self.runtime)?;
        // Also inject 2 transient failures into `LspDeliveryPort::decide_payment_outcome`
        // (dw-6e64ce074f) to verify the bounded retry loop recovers and reaches upstream settlement.
        self.coverage.arm("failpoint:decide_payment_outcome");
        let outcome_fail_hits = self
            .runtime
            .lsp_slot
            .borrow()
            .as_ref()
            .expect("LSP runtime must be active")
            ._runtime
            .fail_payment_outcome(hash3, 2);
        // Exercise `DropResponseAfterCommit` on sibling mutating RPC `settle_invoice`.
        let drops_before_settle = self.wallet_rpc(0).responses_dropped();
        self.wallet_rpc(0)
            .set_fault(Some(LspRpcFault::DropResponseAfterCommit {
                method: Some("settle_invoice"),
                once: true,
            }));
        let settle_err = self.wallet_call(0, |reply| WalletCommand::SettleInvoice {
            payment_hash: hash3,
            preimage: pre3,
            reply,
        });
        ensure!(
            settle_err.is_err() && self.wallet_rpc(0).responses_dropped() > drops_before_settle,
            "DropResponseAfterCommit on settle_invoice did not fire"
        );
        self.until("LSP hits LspSettlingUpstream dual-write boundary", |s| {
            Ok(settle_pause.hit(&s.runtime).then_some(()))
        })?;
        ensure!(
            outcome_fail_hits.load(std::sync::atomic::Ordering::Relaxed) == 2,
            "decide_payment_outcome retry failpoint did not fire twice"
        );
        self.coverage
            .record_fired("failpoint:decide_payment_outcome", 2);
        self.coverage.record_fired("pause:LspSettlingUpstream", 1);
        self.runtime.crash(lsp_node);
        settle_pause.heal(&mut self.runtime);
        for _ in 0..4 {
            self.step()?;
        }
        self.runtime.restart(lsp_node);
        self.wait_lsp_ready()?;
        self.start_lsp_watchtower()?;
        self.until(
            "p3 settles upstream after LspSettlingUpstream crash recovery",
            |s| {
                let payer_ok =
                    s.runtime.payment_status(PUBLIC_PAYER_A, hash3) == Some(PaymentStatus::Success);
                let delivery_ok = s
                    .lsp_delivery_now(hash3)
                    .is_some_and(|d| matches!(d.status, LspPaymentDeliveryStatus::Succeeded));
                Ok((payer_ok && delivery_ok).then_some(()))
            },
        )?;
        self.runtime.note(format_args!(
            "LSP dual-write boundaries verified for {hash3}"
        ));

        // Phase 3b: Exercise sibling dual-write crash boundaries (`LspDispatchBeforeInFlight` and
        // `InvoiceCancelledBeforeLspNotify`) plus `DropResponseAfterCommit` on `new_invoice`.
        let pre4 = Hash256::from([0x44; 32]);
        let hash4: Hash256 = HashAlgorithm::CkbHash.hash(pre4).into();
        let drops_before_new_inv = self.wallet_rpc(0).responses_dropped();
        self.wallet_rpc(0)
            .set_fault(Some(LspRpcFault::DropResponseAfterCommit {
                method: Some("new_invoice"),
                once: true,
            }));
        let new_inv_err = self.wallet_call(0, |reply| WalletCommand::CreateHoldInvoice {
            amount: 550 * 100_000_000,
            payment_hash: hash4,
            preimage: pre4,
            reply,
        });
        ensure!(
            new_inv_err.is_err() && self.wallet_rpc(0).responses_dropped() > drops_before_new_inv,
            "DropResponseAfterCommit on new_invoice did not fire"
        );
        let inv4_res: GetInvoiceResult =
            self.wallet_call(0, |reply| WalletCommand::GetInvoice {
                payment_hash: hash4,
                reply,
            })?;
        self.coverage.arm("pause:LspDispatchBeforeInFlight");
        let inflight_pause = super::faults::Fault::ProtocolPause {
            node: lsp_node,
            channel: hash4,
            point: super::faults::ProtocolPoint::LspDispatchBeforeInFlight,
            preceding_hits: 0,
        }
        .inject(&mut self.runtime)?;
        let sent_hash4 = self.pay(
            PUBLIC_PAYER_A,
            SendPaymentCommand {
                invoice: Some(inv4_res.invoice_address),
                ..Default::default()
            },
        )?;
        ensure!(sent_hash4 == hash4);
        self.until(
            "LSP hits LspDispatchBeforeInFlight dual-write boundary",
            |s| Ok(inflight_pause.hit(&s.runtime).then_some(())),
        )?;
        self.coverage
            .record_fired("pause:LspDispatchBeforeInFlight", 1);
        self.runtime.crash(lsp_node);
        inflight_pause.heal(&mut self.runtime);
        for _ in 0..4 {
            self.step()?;
        }
        self.runtime.restart(lsp_node);
        self.wait_lsp_ready()?;
        self.start_lsp_watchtower()?;
        self.until(
            "Public A reconnects after LspDispatchBeforeInFlight crash",
            |s| Ok(s.runtime.link(PUBLIC_PAYER_A, lsp_node).then_some(())),
        )?;
        let _ = self.lsp_call(|reply| LspServiceMessage::EnsureTenant(tenant_id.clone(), reply))?;
        self.until(
            "wallet receives hold invoice 4 after LspDispatchBeforeInFlight crash recovery",
            |s| {
                Ok((s
                    .wallet_invoice_status_from_store(&tenant_id, hash4)
                    .unwrap_or(None)
                    == Some(CkbInvoiceStatus::Received))
                .then_some(()))
            },
        )?;

        self.coverage.arm("pause:InvoiceCancelledBeforeLspNotify");
        let cancel_pause = super::faults::Fault::ProtocolPause {
            node: lsp_node,
            channel: hash4,
            point: super::faults::ProtocolPoint::InvoiceCancelledBeforeLspNotify,
            preceding_hits: 0,
        }
        .inject(&mut self.runtime)?;
        let (cancel_tx, mut cancel_rx) = oneshot::channel();
        self.runtime.wallets.borrow()[0]
            .commands
            .as_ref()
            .context("SDK-0 offline")?
            .send(WalletCommand::CancelInvoice {
                payment_hash: hash4,
                reply: cancel_tx,
            })
            .map_err(|_| anyhow!("SDK-0 closed"))?;
        self.until(
            "LSP hits InvoiceCancelledBeforeLspNotify dual-write boundary",
            |s| Ok(cancel_pause.hit(&s.runtime).then_some(())),
        )?;
        self.coverage
            .record_fired("pause:InvoiceCancelledBeforeLspNotify", 1);
        self.runtime.crash(lsp_node);
        cancel_pause.heal(&mut self.runtime);
        for _ in 0..4 {
            self.step()?;
        }
        self.runtime.restart(lsp_node);
        self.wait_lsp_ready()?;
        self.start_lsp_watchtower()?;
        let _ = self.until(
            "interrupted cancel_invoice completes or fails",
            |_| match cancel_rx.try_recv() {
                Ok(_) | Err(oneshot::error::TryRecvError::Closed) => Ok(Some(())),
                Err(oneshot::error::TryRecvError::Empty) => Ok(None),
            },
        );
        let _ = self.lsp_call(|reply| LspServiceMessage::EnsureTenant(tenant_id.clone(), reply))?;
        self.until(
            "p4 fails cleanly upstream after InvoiceCancelledBeforeLspNotify crash recovery",
            |s| {
                let payer_failed =
                    s.runtime.payment_status(PUBLIC_PAYER_A, hash4) == Some(PaymentStatus::Failed);
                let delivery_failed = s
                    .lsp_delivery_now(hash4)
                    .is_some_and(|d| matches!(d.status, LspPaymentDeliveryStatus::Failed { .. }));
                Ok((payer_failed && delivery_failed).then_some(()))
            },
        )?;
        self.runtime.note(format_args!(
            "LSP sibling dual-write boundaries verified for {hash4}"
        ));

        self.wait_tenant_idle(&tenant_id)?;
        let settlements = fnn::simulation::take_tlc_settlements();
        crate::oracle::HostedChannelConservationOracle::audit(
            &self.runtime,
            &settlements,
            &self.coverage,
        )?;
        self.verify_lsp_indexes(&[PUBLIC_PAYER_A, lsp_node], &[tenant_id])?;
        let nonce_audits: u64 = self
            .runtime
            .wallets
            .borrow()
            .iter()
            .map(|w| w.musig2_nonce_audits)
            .sum();
        for (idx, w) in self.runtime.wallets.borrow().iter().enumerate() {
            ensure!(
                w.fatal_nonce_reuse.is_none(),
                "MuSig2 nonce reuse recorded on {}: {:?}",
                WALLET_HOSTS[idx],
                w.fatal_nonce_reuse
            );
        }
        self.coverage
            .add("musig2_nonce_audit_checked", nonce_audits);
        Ok(())
    }

    pub(super) fn lsp_signer_faults(&mut self) -> Result<()> {
        fnn::simulation::observe_tlc_settlements();
        let lsp_node = self.lsp_node()?;
        self.start_lsp_watchtower()?;
        let _public_edge = self.open_between(
            PUBLIC_PAYER_A,
            lsp_node,
            FUNDING_AMOUNT,
            0,
            true,
            OpeningFault::None,
        )?;
        self.wait_trampoline_ready(PUBLIC_PAYER_A, lsp_node)?;
        self.wait_wallet_online(0)?;

        let tenant_id = self.wallet_call(0, |reply| WalletCommand::Register { reply })?;
        let channel_id = self.wallet_call(0, |reply| WalletCommand::OpenChannel {
            funding_amount: TENANT_FUNDING_AMOUNT,
            reply,
        })?;
        self.wait_tenant_channel_online(&tenant_id, channel_id)?;

        // Phase 1: Abrupt wallet crash mid-AwaitingSignature + dropped RPC response after commit
        // + duplicate submit_channel_signature + conflicting signature rejection.
        let pre1 = Hash256::from([0x41; 32]);
        let hash1: Hash256 = HashAlgorithm::CkbHash.hash(pre1).into();
        let inv1 = self.wallet_call(0, |reply| WalletCommand::CreateHoldInvoice {
            amount: 900 * 100_000_000,
            payment_hash: hash1,
            preimage: pre1,
            reply,
        })?;
        // Pause external wallet signing so the tenant channel pauses in AwaitingSignature.
        self.runtime.wallets.borrow()[0].signing_paused.set(true);
        let sent_hash1 = self.pay(
            PUBLIC_PAYER_A,
            SendPaymentCommand {
                invoice: Some(inv1.invoice_address),
                ..Default::default()
            },
        )?;
        ensure!(sent_hash1 == hash1);
        self.until("tenant channel pauses in AwaitingSignature", |s| {
            Ok(s.tenant_channel_awaiting_signature(&tenant_id, channel_id)
                .then_some(()))
        })?;
        self.runtime.note(format_args!(
            "SDK-0 abrupt crash while channel {channel_id} is AwaitingSignature"
        ));
        self.runtime.crash_wallet(0);
        for _ in 0..5 {
            self.step()?;
        }
        self.runtime.restart_wallet(0);
        self.wait_wallet_online(0)?;

        // Drop the RPC response AFTER LSP commits submit_channel_signature, then duplicate the next one!
        self.wallet_rpc(0)
            .set_fault(Some(LspRpcFault::DropResponseAfterCommit {
                method: Some("submit_channel_signature"),
                once: true,
            }));
        self.runtime.wallets.borrow()[0].signing_paused.set(false);
        self.until(
            "submit_channel_signature response dropped after commit",
            |s| Ok((s.wallet_rpc(0).responses_dropped() >= 1).then_some(())),
        )?;
        self.wallet_rpc(0)
            .set_fault(Some(LspRpcFault::DuplicateRequest {
                method: Some("submit_channel_signature"),
                copies: 2,
                once: true,
            }));
        // Also exercise torn dual-file SDK wallet crash (sdk_store.bin written, session_state.json skipped).
        self.runtime.wallets.borrow()[0]
            .sdk_fault
            .set(Some(SdkSignerFault::CrashBetweenStoreAndSessionFile));
        self.until("SDK-0 hits CrashBetweenStoreAndSessionFile", |s| {
            Ok((!s.runtime.wallets.borrow()[0].online
                && s.runtime.wallets.borrow()[0].sdk_faults_hit >= 1)
                .then_some(()))
        })?;
        self.runtime.restart_wallet(0);
        self.wait_wallet_online(0)?;
        self.wallet_rpc(0)
            .set_fault(Some(LspRpcFault::ConcurrentDuplicateRequest {
                method: Some("submit_channel_signature"),
                copies: 2,
                once: true,
            }));
        self.until(
            "payment p1 reaches Received despite crash, dropped response, and duplicate sig",
            |s| {
                Ok((s
                    .wallet_invoice_status_from_store(&tenant_id, hash1)
                    .unwrap_or(None)
                    == Some(CkbInvoiceStatus::Received))
                .then_some(()))
            },
        )?;
        ensure!(
            self.wallet_rpc(0).duplicates_sent() >= 1,
            "duplicate submit_channel_signature did not fire"
        );

        // Explicitly replay the last channel signature both identically (AlreadyApplied) and with
        // a corrupted byte (rejected).
        let exact_replay =
            self.wallet_call(0, |reply| WalletCommand::ReplayLastChannelSignature {
                conflicting: false,
                reply,
            })?;
        ensure!(
            exact_replay.contains("AlreadyApplied"),
            "exact channel signature replay returned {exact_replay}"
        );
        let conflict_replay =
            self.wallet_call(0, |reply| WalletCommand::ReplayLastChannelSignature {
                conflicting: true,
                reply,
            })?;
        ensure!(
            !conflict_replay.contains("Applied"),
            "conflicting channel signature was unexpectedly accepted: {conflict_replay}"
        );
        self.runtime.note(format_args!(
            "LSP channel signature replay={exact_replay} conflicting={conflict_replay}"
        ));

        self.wallet_call(0, |reply| WalletCommand::SettleInvoice {
            payment_hash: hash1,
            preimage: pre1,
            reply,
        })?;
        self.until("p1 settles cleanly after signer faults", |s| {
            Ok(
                (s.runtime.payment_status(PUBLIC_PAYER_A, hash1) == Some(PaymentStatus::Success)
                    && s.wallet_invoice_status_from_store(&tenant_id, hash1)
                        .unwrap_or(None)
                        == Some(CkbInvoiceStatus::Paid))
                .then_some(()),
            )
        })?;

        // Exercise genuine torn dual-file crash (`sdk_store.bin` has `authorize_payment`,
        // `session_state.json` omits `pending_outbound`) during outbound `SendPayment`, then
        // restart Wallet 0 and verify clean retry and settlement!
        let torn_pre = Hash256::from([0x49; 32]);
        let torn_hash: Hash256 = HashAlgorithm::CkbHash.hash(torn_pre).into();
        let torn_amount: u128 = 100 * 100_000_000;
        let payer_a_key = fnn::fiber::Privkey::from([(PUBLIC_PAYER_A + 1) as u8; 32]);
        let torn_invoice = InvoiceBuilder::new(Currency::Fibd)
            .amount(Some(torn_amount))
            .payment_preimage(torn_pre)
            .payment_secret(Hash256::from([0x4a; 32]))
            .payee_pub_key(payer_a_key.pubkey().into())
            .build_with_sign(|msg| {
                secp256k1::SECP256K1.sign_ecdsa_recoverable(msg, &payer_a_key.0)
            })?;
        self.runtime
            .store(PUBLIC_PAYER_A)?
            .insert_invoice(torn_invoice.clone(), Some(torn_pre))?;
        let torn_inv = torn_invoice.to_string();
        let torn_hits_before = self.runtime.wallets.borrow()[0].sdk_faults_hit;
        self.coverage.arm("sdk_torn_dual_file_send_payment");
        self.runtime.wallets.borrow()[0]
            .sdk_fault
            .set(Some(SdkSignerFault::CrashBetweenStoreAndSessionFile));
        let torn_err = self.wallet_call(0, |reply| WalletCommand::SendPayment {
            channel_id,
            invoice: torn_inv.clone(),
            amount: torn_amount,
            payment_hash: torn_hash,
            use_trampoline: true,
            reply,
        });
        ensure!(
            torn_err.is_err()
                && !self.runtime.wallets.borrow()[0].online
                && self.runtime.wallets.borrow()[0].sdk_faults_hit > torn_hits_before,
            "SDK-0 did not hit CrashBetweenStoreAndSessionFile during SendPayment"
        );
        self.coverage
            .record_fired("sdk_torn_dual_file_send_payment", 1);
        self.runtime.restart_wallet(0);
        self.wait_wallet_online(0)?;
        let retry_res = self.wallet_call(0, |reply| WalletCommand::SendPayment {
            channel_id,
            invoice: torn_inv,
            amount: torn_amount,
            payment_hash: torn_hash,
            use_trampoline: true,
            reply,
        })?;
        ensure!(Hash256::from(retry_res.payment_hash) == torn_hash);
        self.until(
            "outbound payment settles after torn dual-file SendPayment crash recovery",
            |s| {
                Ok((s
                    .runtime
                    .store(PUBLIC_PAYER_A)?
                    .get_invoice_status(&torn_hash)
                    == Some(CkbInvoiceStatus::Paid))
                .then_some(()))
            },
        )?;

        // Exercise previously-uncovered fiber-lsp-sdk recovery APIs on the live wallet session.
        self.wallet_call(0, |reply| WalletCommand::ExerciseSdkRecoveryApis {
            channel_id,
            reply,
        })?;
        self.coverage.hit("sdk_recovery_apis_verified");

        // Phase 2: Long offline with committed TLC -> LSP force-closes private channel
        // -> wallet returns online -> self-funded external watchtower settlement with duplicate RPC!
        let pre2 = Hash256::from([0x42; 32]);
        let hash2: Hash256 = HashAlgorithm::CkbHash.hash(pre2).into();
        let inv2 = self.wallet_call(0, |reply| WalletCommand::CreateHoldInvoice {
            amount: 1_000 * 100_000_000,
            payment_hash: hash2,
            preimage: pre2,
            reply,
        })?;
        let sent_hash2 = self.pay(
            PUBLIC_PAYER_A,
            SendPaymentCommand {
                invoice: Some(inv2.invoice_address),
                ..Default::default()
            },
        )?;
        ensure!(sent_hash2 == hash2);
        self.until("p2 committed on hosted tenant channel", |s| {
            Ok((s
                .wallet_invoice_status_from_store(&tenant_id, hash2)
                .unwrap_or(None)
                == Some(CkbInvoiceStatus::Received))
            .then_some(()))
        })?;

        // Wallet goes long offline; LSP force-closes the private channel.
        self.runtime.crash_wallet(0);
        let shutdown_reply = self.runtime.request(lsp_node, |reply| {
            FiberActorCommand::ControlFiberChannel(fnn::fiber::channel::ChannelCommandWithId {
                channel_id,
                command: fnn::fiber::channel::ChannelCommand::Shutdown(
                    fnn::fiber::channel::ShutdownCommand {
                        close_script: None,
                        fee_rate: None,
                        force: true,
                    },
                    reply,
                ),
            })
        })?;
        self.reply("LSP force close hosted tenant channel", shutdown_reply)?;
        let commitment = self.until("LSP force close confirmed on chain", |s| {
            Ok(s.runtime.channel(lsp_node, &channel_id).and_then(|state| {
                matches!(state.state, ChannelState::Closed(flags) if flags.contains(CloseFlags::UNCOOPERATIVE_LOCAL))
                    .then(|| state.shutdown_transaction_hash.clone().map(Hash256::from))
                    .flatten()
            }))
        })?;
        self.runtime.note(format_args!(
            "LSP force-closed private channel {channel_id} commitment={commitment} while SDK-0 offline"
        ));

        // Advance virtual clock by ~1s (past 1-epoch commitment delay = 50ms in DST) while keeping
        // p2's TLC UNEXPIRED: LSP does not hold pre2 so it cannot claim p2; when SDK-0 returns
        // online and registers pre2 via tenant watchtower RPC `create_preimage`, the tenant
        // watchtower emits ExternalFundingRequired and SDK-0 self-funds & signs the on-chain
        // settlement (with duplicate submit_watchtower_signature injected).
        self.advance_clock_past(self.clock_ms());

        // Wallet returns online after long offline; registers pre2 via tenant watchtower RPC
        // and exercises DropResponseAfterCommit + duplicate + exact/conflicting replay on submit_watchtower_signature!
        self.runtime.restart_wallet(0);
        self.wait_wallet_online(0)?;
        self.wallet_call(0, |reply| WalletCommand::CreateWatchPreimage {
            payment_hash: hash2,
            preimage: pre2,
            reply,
        })?;
        // Exercise all 4 watchtower SdkSignerFault branches (DismissNextConfirmation + 3 crash
        // boundaries around watchtower persistence/submission) before allowing final submission!
        let wt_dismiss_before = self.runtime.wallets.borrow()[0].sdk_confirmations_dismissed;
        self.coverage.arm("watchtower_sdk_dismiss_confirmation");
        self.runtime.wallets.borrow()[0]
            .sdk_fault
            .set(Some(SdkSignerFault::DismissNextConfirmation));
        self.until(
            "SDK-0 dismisses watchtower confirmation with zero store mutation",
            |s| {
                if s.runtime.elapsed().as_millis().is_multiple_of(50) {
                    s.scan_onchain([lsp_node])?;
                }
                Ok(
                    (s.runtime.wallets.borrow()[0].sdk_confirmations_dismissed > wt_dismiss_before)
                        .then_some(()),
                )
            },
        )?;
        self.coverage
            .record_fired("watchtower_sdk_dismiss_confirmation", 1);

        for (label, fault) in [
            (
                "watchtower_sdk_skip_persist_crash",
                SdkSignerFault::SkipPersistAfterConfirmCrash,
            ),
            (
                "watchtower_sdk_between_store_and_session_crash",
                SdkSignerFault::CrashBetweenStoreAndSessionFile,
            ),
            (
                "watchtower_sdk_after_persist_before_submit_crash",
                SdkSignerFault::CrashAfterPersistBeforeSubmit,
            ),
        ] {
            let hits_before = self.runtime.wallets.borrow()[0].sdk_faults_hit;
            self.coverage.arm(label);
            self.runtime.wallets.borrow()[0].sdk_fault.set(Some(fault));
            self.until(label, |s| {
                if s.runtime.elapsed().as_millis().is_multiple_of(50) {
                    s.scan_onchain([lsp_node])?;
                }
                Ok((!s.runtime.wallets.borrow()[0].online
                    && s.runtime.wallets.borrow()[0].sdk_faults_hit > hits_before)
                    .then_some(()))
            })?;
            self.coverage.record_fired(label, 1);
            self.runtime.restart_wallet(0);
            self.wait_wallet_online(0)?;
        }

        let drops_before_wt = self.wallet_rpc(0).responses_dropped();
        self.coverage.arm("lsp_rpc_drop_watchtower_sig");
        self.wallet_rpc(0)
            .set_fault(Some(LspRpcFault::DropResponseAfterCommit {
                method: Some("submit_watchtower_signature"),
                once: true,
            }));
        self.until(
            "submit_watchtower_signature response dropped after commit",
            |s| {
                if s.runtime.elapsed().as_millis().is_multiple_of(50) {
                    s.scan_onchain([lsp_node])?;
                }
                Ok((s.wallet_rpc(0).responses_dropped() > drops_before_wt).then_some(()))
            },
        )?;
        self.coverage.record_fired("lsp_rpc_drop_watchtower_sig", 1);
        let tenant_ctx = self
            .lsp_call(|reply| LspServiceMessage::GetTenantRpcContext(tenant_id.clone(), reply))?;
        self.until(
            "external SDK wallet self-funds and settles p2 TLC on-chain via watchtower",
            |s| {
                if s.runtime.elapsed().as_millis().is_multiple_of(50) {
                    s.scan_onchain([lsp_node])?;
                    tenant_ctx.check_channels_shutdown();
                }
                let settled = s.runtime.chain.commitment_settled(commitment);
                let payer_ok =
                    s.runtime.payment_status(PUBLIC_PAYER_A, hash2) == Some(PaymentStatus::Success);
                let signed = s.runtime.wallets.borrow()[0].watchtower_sigs_applied
                    + s.runtime.wallets.borrow()[0].watchtower_sigs_already_applied
                    >= 1
                    || s.runtime.wallets.borrow()[0].last_watchtower_sig.is_some();
                let lsp_closed = s
                    .runtime
                    .channel(lsp_node, &channel_id)
                    .is_some_and(|st| st.is_closed() && !st.is_waiting_onchain_settlement());
                let tenant_closed = s
                    .tenant_channel_state(&tenant_id, channel_id)?
                    .is_some_and(|st| st.is_closed() && !st.is_waiting_onchain_settlement());
                Ok((settled && payer_ok && signed && lsp_closed && tenant_closed).then_some(()))
            },
        )?;
        self.wallet_rpc(0)
            .set_fault(Some(LspRpcFault::DuplicateRequest {
                method: Some("submit_watchtower_signature"),
                copies: 2,
                once: true,
            }));
        let wt_exact =
            self.wallet_call(0, |reply| WalletCommand::ReplayLastWatchtowerSignature {
                conflicting: false,
                reply,
            })?;
        let wt_conflict =
            self.wallet_call(0, |reply| WalletCommand::ReplayLastWatchtowerSignature {
                conflicting: true,
                reply,
            })?;
        ensure!(
            !wt_conflict.contains("Applied"),
            "conflicting watchtower signature replay was unexpectedly accepted: {wt_conflict}"
        );
        self.runtime.note(format_args!(
            "SDK-0 self-funded external watchtower settled commitment={commitment} watchtower_sigs={} exact_replay={wt_exact} conflicting={wt_conflict}",
            self.runtime.wallets.borrow()[0].watchtower_sigs_applied
        ));

        let settlements = fnn::simulation::take_tlc_settlements();
        crate::oracle::HostedChannelConservationOracle::audit(
            &self.runtime,
            &settlements,
            &self.coverage,
        )?;
        self.verify_lsp_indexes(&[PUBLIC_PAYER_A, lsp_node], &[tenant_id])?;
        let nonce_audits: u64 = self
            .runtime
            .wallets
            .borrow()
            .iter()
            .map(|w| w.musig2_nonce_audits)
            .sum();
        for (idx, w) in self.runtime.wallets.borrow().iter().enumerate() {
            ensure!(
                w.fatal_nonce_reuse.is_none(),
                "MuSig2 nonce reuse recorded on {}: {:?}",
                WALLET_HOSTS[idx],
                w.fatal_nonce_reuse
            );
        }
        self.coverage
            .add("musig2_nonce_audit_checked", nonce_audits);
        Ok(())
    }

    pub(super) fn bootstrap_random_lsp(
        &mut self,
        public_nodes: usize,
        chaos: bool,
    ) -> Result<RandomLspState> {
        let lsp_node = self.lsp_node()?;
        self.wait_lsp_ready()?;
        self.sync_lsp_trampoline_gossip(public_nodes)?;

        let wallet_count = self.runtime.wallets.borrow().len();
        let mut tenant_ids = Vec::with_capacity(wallet_count);
        let mut tenant_channels = Vec::with_capacity(wallet_count);
        for wallet in 0..wallet_count {
            self.wait_wallet_online(wallet)?;
            if wallet == 0 {
                self.wallet_rpc(wallet)
                    .set_fault(Some(LspRpcFault::DuplicateRequest {
                        method: Some("lsp_register_tenant"),
                        copies: 2,
                        once: true,
                    }));
            }
            let tenant_id = self.wallet_call(wallet, |reply| WalletCommand::Register { reply })?;
            tenant_ids.push(tenant_id);
        }

        // Open SDK-0's primary channel (with external-funding RPC drop + duplicate submit under chaos)
        // AND a secondary channel on SDK-0 to exercise multi-channel tenant isolation & cooperative close.
        if chaos {
            self.wallet_rpc(0)
                .set_fault(Some(LspRpcFault::DropResponseAfterCommit {
                    method: Some("open_channel_with_external_funding"),
                    once: true,
                }));
        }
        let ch0_primary = self.wallet_call(0, |reply| WalletCommand::OpenChannel {
            funding_amount: TENANT_FUNDING_AMOUNT,
            reply,
        })?;
        self.wait_tenant_channel_online(&tenant_ids[0], ch0_primary)?;

        if chaos {
            self.wallet_rpc(0)
                .set_fault(Some(LspRpcFault::DuplicateRequest {
                    method: Some("submit_signed_funding_tx"),
                    copies: 2,
                    once: true,
                }));
        }
        let secondary_channel_0 = self.wallet_call(0, |reply| WalletCommand::OpenChannel {
            funding_amount: TENANT_FUNDING_AMOUNT / 2,
            reply,
        })?;
        self.wait_tenant_channel_online(&tenant_ids[0], secondary_channel_0)?;

        // Open SDK-1's hosted channel.
        let ch1 = self.wallet_call(1, |reply| WalletCommand::OpenChannel {
            funding_amount: TENANT_FUNDING_AMOUNT,
            reply,
        })?;
        self.wait_tenant_channel_online(&tenant_ids[1], ch1)?;

        tenant_channels.push(ch0_primary);
        tenant_channels.push(ch1);

        // Open hosted channels for all remaining wallets (`2..wallet_count`), saturating
        // `max_active_tenants = wallet_count - 1` and exercising automatic LRU eviction cleanly.
        for wallet in 2..wallet_count {
            for prev_id in tenant_ids.iter().take(wallet) {
                self.wait_tenant_idle(prev_id)?;
            }
            let _ = self.lsp_call(|reply| {
                LspServiceMessage::EnsureTenant(tenant_ids[0].clone(), reply)
            })?;
            let _ = self.lsp_call(|reply| {
                LspServiceMessage::EnsureTenant(tenant_ids[wallet].clone(), reply)
            })?;
            let ch = self.wallet_call(wallet, |reply| WalletCommand::OpenChannel {
                funding_amount: TENANT_FUNDING_AMOUNT,
                reply,
            })?;
            self.wait_tenant_channel_online(&tenant_ids[wallet], ch)?;
            self.wait_tenant_idle(&tenant_ids[wallet])?;
            tenant_channels.push(ch);
        }

        // Restore all non-SDK-2 tenants (`0`, `1`, and `3..wallet_count`) active so all
        // `max_active_tenants` slots are filled and `SDK-2` starts Cold for downstream probes.
        let _ =
            self.lsp_call(|reply| LspServiceMessage::EnsureTenant(tenant_ids[0].clone(), reply))?;
        let _ =
            self.lsp_call(|reply| LspServiceMessage::EnsureTenant(tenant_ids[1].clone(), reply))?;
        for extra_id in tenant_ids.iter().take(wallet_count).skip(3) {
            let _ = self.lsp_call(|reply| {
                LspServiceMessage::EnsureTenant(extra_id.clone(), reply)
            })?;
        }
        self.wait_tenant_channel_online(&tenant_ids[1], ch1)?;

        self.runtime.note(format_args!(
            "random LSP {} bootstrapped {} public peers and {} SDK wallets (max_active_tenants={}, SDK-0 dual-channel)",
            NAMES[lsp_node],
            public_nodes,
            wallet_count,
            wallet_count.saturating_sub(1)
        ));
        Ok(RandomLspState {
            lsp_node,
            tenant_ids,
            tenant_channels,
            secondary_channel_0,
        })
    }

    pub(super) fn run_random_lsp_workload(
        &mut self,
        seed: u64,
        state: &RandomLspState,
        public_nodes: usize,
        payments: usize,
        chaos: bool,
    ) -> Result<RandomLspSummary> {
        let lsp_node = state.lsp_node;
        let tenant_ids = &state.tenant_ids;
        let tenant_channels = &state.tenant_channels;

        self.wait_lsp_ready()?;
        self.sync_lsp_trampoline_gossip(public_nodes)?;
        for wallet in 0..2 {
            self.ensure_wallet_online(wallet)?;
            let _ = self.lsp_call(|reply| {
                LspServiceMessage::EnsureTenant(tenant_ids[wallet].clone(), reply)
            })?;
            self.wait_tenant_channel_online(&tenant_ids[wallet], tenant_channels[wallet])?;
        }

        let public_peers: Vec<usize> = (0..public_nodes).filter(|&n| n != lsp_node).collect();
        let mut rng = StdRng::seed_from_u64(seed ^ 0x6c73_702d_6473);
        // Sample explicit hops independently of payment and fault selection. Hosted invoices
        // also carry an LSP hint that the payment actor can use when no hop is supplied.
        let mut trampoline_rng = domain_rng(seed, b"lsptramp");
        let mut public_invoice_rng = domain_rng(seed, b"lspoutph");
        let mut adv_rng = StdRng::seed_from_u64(seed ^ 0x6164_766c_7370_6473);
        let mut client_adv_rng = StdRng::seed_from_u64(seed ^ 0x6d61_6c73_646b_6164);
        let mut client_attack_order = [0u8, 1, 2];
        client_attack_order.shuffle(&mut client_adv_rng);
        let slow_window = (chaos && payments > 0).then(|| {
            let start = adv_rng.random_range(0..payments);
            let end = (start + adv_rng.random_range(2..=3)).min(payments);
            let wallet = adv_rng.random_range(0..2);
            (start, end, wallet)
        });
        let (
            rejections_before,
            bad_sig_before,
            replay_before,
            withhold_before,
            nonce_audits_before,
        ) = {
            let wallets = self.runtime.wallets.borrow();
            let rejections: u64 = wallets
                .iter()
                .take(2)
                .map(|w| w.sdk_rejections_verified)
                .sum();
            let bad_sig: u64 = wallets
                .iter()
                .take(2)
                .map(|w| w.malicious_sdk_bad_sig_rejected)
                .sum();
            let replay: u64 = wallets
                .iter()
                .take(2)
                .map(|w| w.malicious_sdk_replay_rejected)
                .sum();
            let withhold: u64 = wallets
                .iter()
                .take(2)
                .map(|w| w.malicious_sdk_withhold_handled)
                .sum();
            let nonce_audits: u64 = wallets.iter().map(|w| w.musig2_nonce_audits).sum();
            (rejections, bad_sig, replay, withhold, nonce_audits)
        };
        let mut succeeded = 0usize;
        let mut cancelled_invoices = 0usize;
        let mut expired_long_offline = 0usize;
        let mut crashes_injected = 0usize;
        let mut lsp_crashes_injected = 0usize;
        let mut sdk_faults_injected = 0usize;
        let dups_before: u64 = (0..2).map(|w| self.wallet_rpc(w).duplicates_sent()).sum();
        let drops_before: u64 = (0..2).map(|w| self.wallet_rpc(w).responses_dropped()).sum();
        let forced_oversized_wallet = domain_rng(seed, b"lspovers").random_range(0..2);
        let mut forced_oversized_pending = chaos;
        let mut replacement_public_edge = None;

        for seq in 0..payments {
            let use_trampoline = trampoline_rng.random_ratio(3, 10);
            if let Some((start, end, slow_wallet)) = slow_window {
                if seq == start {
                    let poll_ms = adv_rng.random_range(15..=60);
                    let sign_ms = adv_rng.random_range(15..=60);
                    {
                        let wallets = self.runtime.wallets.borrow();
                        let mut policy = wallets[slow_wallet].sdk_policy.borrow_mut();
                        policy.poll_delay = Duration::from_millis(poll_ms);
                        policy.sign_delay = Duration::from_millis(sign_ms);
                    }
                    self.coverage.hit("lsp_slow_signer");
                    self.runtime.note(format_args!(
                        "lsp-random #{seq} armed SlowSigner {} poll={poll_ms}ms sign={sign_ms}ms",
                        WALLET_HOSTS[slow_wallet]
                    ));
                } else if seq == end {
                    let wallets = self.runtime.wallets.borrow();
                    let mut policy = wallets[slow_wallet].sdk_policy.borrow_mut();
                    policy.poll_delay = Duration::ZERO;
                    policy.sign_delay = Duration::ZERO;
                }
            }
            // Keep amounts modest (10..60 CKB) so multi-hop public channels retain liquidity
            // across the combined public + LSP workload.
            let amount = (rng.random_range(100..=600) as u128) * 10_000_000;
            let mut pre_bytes = [0u8; 32];
            rng.fill(&mut pre_bytes);
            let preimage = Hash256::from(pre_bytes);
            let payment_hash: Hash256 = HashAlgorithm::CkbHash.hash(preimage).into();
            let force_oversized = forced_oversized_pending;
            let kind = if force_oversized {
                0
            } else {
                rng.random_range(0..4)
            };

            match kind {
                // 0 or 1: Any reachable public peer (direct or multi-hop!) -> Hosted SDK wallet
                0 | 1 => {
                    let wallet = if force_oversized {
                        forced_oversized_wallet
                    } else {
                        rng.random_range(0..2)
                    };
                    let tenant_id = &tenant_ids[wallet];
                    self.ensure_wallet_online(wallet)?;
                    let inv: InvoiceResult =
                        self.wallet_call(wallet, |reply| WalletCommand::CreateHoldInvoice {
                            amount,
                            payment_hash,
                            preimage,
                            reply,
                        })?;
                    let mut candidates = public_peers.clone();
                    candidates.shuffle(&mut rng);
                    let payer = if force_oversized {
                        let (payer, edge) = self.pick_oversized_probe_payer(
                            lsp_node,
                            &candidates,
                            &inv.invoice_address,
                            amount,
                        )?;
                        replacement_public_edge = edge;
                        Some(payer)
                    } else {
                        self.pick_public_payer(&candidates, &inv.invoice_address)?
                    };
                    let Some(payer) = payer else {
                        self.run_tenant_to_tenant_payment(
                            seq,
                            1 - wallet,
                            wallet,
                            tenant_ids,
                            tenant_channels,
                            amount,
                            payment_hash,
                            preimage,
                            &inv.invoice_address,
                            use_trampoline,
                            chaos,
                            &mut rng,
                        )?;
                        succeeded += 1;
                        continue;
                    };

                    let oversized_rejections_before = if force_oversized {
                        forced_oversized_pending = false;
                        self.runtime.wallets.borrow()[wallet]
                            .sdk_policy
                            .borrow_mut()
                            .lsp_tamper = Some(LspTamperKind::ExcessWitnessTlcCount);
                        self.coverage.arm("lsp_oversized_snapshot_rejected");
                        self.runtime.note(format_args!(
                            "lsp-random #{seq} armed ExcessWitnessTlcCount for {}",
                            WALLET_HOSTS[wallet]
                        ));
                        Some(self.runtime.wallets.borrow()[wallet].sdk_rejections_verified)
                    } else {
                        None
                    };
                    let fault_roll = if force_oversized {
                        // Compose ExcessWitnessTlcCount with signing-compatible RPC chaos
                        // (duplicate / drop-response / delay / clean) rather than disabling chaos.
                        [2, 3, 4, 99][adv_rng.random_range(0..4)]
                    } else if chaos {
                        rng.random_range(0..13)
                    } else {
                        99
                    };
                    if chaos && fault_roll != 0 && fault_roll != 8 {
                        self.maybe_arm_client_signer_attack(
                            wallet,
                            &mut client_adv_rng,
                            &client_attack_order,
                            bad_sig_before,
                            replay_before,
                            withhold_before,
                        );
                    }
                    match fault_roll {
                        // Long offline past buffer_deadline!
                        0 => {
                            self.wait_tenant_idle(tenant_id)?;
                            self.runtime.crash_wallet(wallet);
                            self.evict_tenant_when_idle(tenant_id)?;
                            let _ = self.pay(
                                payer,
                                SendPaymentCommand {
                                    invoice: Some(inv.invoice_address),
                                    ..Default::default()
                                },
                            )?;
                            let deferred =
                                self.until("random long-offline payment buffered", |s| {
                                    if let Some(d) = s.lsp_delivery_now(payment_hash).filter(|d| {
                                        matches!(d.status, LspPaymentDeliveryStatus::Deferred)
                                    }) {
                                        return Ok(Some(Some(d)));
                                    }
                                    if s.runtime.payment_status(payer, payment_hash)
                                        == Some(PaymentStatus::Failed)
                                    {
                                        return Ok(Some(None));
                                    }
                                    Ok(None)
                                })?;
                            if let Some(deferred) = deferred {
                                self.advance_clock_past(deferred.buffer_deadline);
                                self.until("random long-offline payment expired", |s| {
                                    Ok((s.runtime.payment_status(payer, payment_hash)
                                        == Some(PaymentStatus::Failed))
                                    .then_some(()))
                                })?;
                                expired_long_offline += 1;
                            }
                            self.runtime.restart_wallet(wallet);
                            self.wait_wallet_online(wallet)?;
                            let _ = self.lsp_call(|reply| {
                                LspServiceMessage::EnsureTenant(tenant_id.clone(), reply)
                            })?;
                            self.wait_tenant_channel_online(tenant_id, tenant_channels[wallet])?;
                            self.runtime.note(format_args!(
                                "lsp-random #{seq} {}->{} long-offline expired {payment_hash}",
                                NAMES[payer], WALLET_HOSTS[wallet]
                            ));
                            continue;
                        }
                        // Abrupt wallet crash mid-delivery + restart!
                        1 => {
                            self.wait_tenant_idle(tenant_id)?;
                            self.runtime.wallets.borrow()[wallet]
                                .signing_paused
                                .set(true);
                            let _ = self.pay(
                                payer,
                                SendPaymentCommand {
                                    invoice: Some(inv.invoice_address),
                                    ..Default::default()
                                },
                            )?;
                            let reached =
                                self.until("random abrupt crash awaits signature", |s| {
                                    if s.tenant_any_channel_awaiting_signature(tenant_id) {
                                        return Ok(Some(true));
                                    }
                                    if s.runtime.payment_status(payer, payment_hash)
                                        == Some(PaymentStatus::Failed)
                                    {
                                        return Ok(Some(false));
                                    }
                                    Ok(None)
                                })?;
                            if !reached {
                                self.runtime.wallets.borrow()[wallet]
                                    .signing_paused
                                    .set(false);
                                continue;
                            }
                            // Verify EvictTenant refuses to evict a tenant with a pending delivery.
                            let busy_evict = self.lsp_call_raw(|reply| {
                                LspServiceMessage::EvictTenant(tenant_id.clone(), reply)
                            })?;
                            ensure!(
                                busy_evict.is_err(),
                                "EvictTenant unexpectedly evicted tenant {tenant_id} during pending delivery"
                            );
                            self.coverage.hit("lsp_pending_delivery_evict_guarded");
                            self.runtime.crash_wallet(wallet);
                            crashes_injected += 1;
                            for _ in 0..rng.random_range(3..=8) {
                                self.step()?;
                            }
                            self.runtime.restart_wallet(wallet);
                            self.wait_wallet_online(wallet)?;
                            self.runtime.wallets.borrow()[wallet]
                                .signing_paused
                                .set(false);
                        }
                        // Duplicate submit_channel_signature!
                        2 => {
                            if !force_oversized && adv_rng.random_ratio(1, 3) {
                                self.arm_random_channel_tamper(wallet, &mut adv_rng);
                            }
                            self.wallet_rpc(wallet).set_fault(Some(
                                LspRpcFault::DuplicateRequest {
                                    method: Some("submit_channel_signature"),
                                    copies: 2,
                                    once: true,
                                },
                            ));
                            self.coverage.arm("lsp_rpc_duplicate");
                            let _ = self.pay(
                                payer,
                                SendPaymentCommand {
                                    invoice: Some(inv.invoice_address),
                                    ..Default::default()
                                },
                            )?;
                        }
                        // Drop response after commit on submit_channel_signature!
                        3 => {
                            if !force_oversized && adv_rng.random_ratio(1, 3) {
                                self.arm_random_channel_tamper(wallet, &mut adv_rng);
                            }
                            self.wallet_rpc(wallet).set_fault(Some(
                                LspRpcFault::DropResponseAfterCommit {
                                    method: Some("submit_channel_signature"),
                                    once: true,
                                },
                            ));
                            self.coverage.arm("lsp_rpc_drop_response");
                            let _ = self.pay(
                                payer,
                                SendPaymentCommand {
                                    invoice: Some(inv.invoice_address),
                                    ..Default::default()
                                },
                            )?;
                        }
                        // Network partition SDK <-> LSP then repair!
                        4 => {
                            self.runtime.partition_wallet(wallet, true)?;
                            let _ = self.pay(
                                payer,
                                SendPaymentCommand {
                                    invoice: Some(inv.invoice_address),
                                    ..Default::default()
                                },
                            )?;
                            for _ in 0..rng.random_range(6..=14) {
                                self.step()?;
                            }
                            self.runtime.partition_wallet(wallet, false)?;
                        }
                        // Drop one outgoing RPC request so wallet retries on next poll!
                        5 => {
                            if adv_rng.random_ratio(1, 3) {
                                self.arm_random_channel_tamper(wallet, &mut adv_rng);
                            }
                            self.wallet_rpc(wallet)
                                .set_fault(Some(LspRpcFault::DropRequest {
                                    method: Some("submit_channel_signature"),
                                    once: true,
                                }));
                            let _ = self.pay(
                                payer,
                                SendPaymentCommand {
                                    invoice: Some(inv.invoice_address),
                                    ..Default::default()
                                },
                            )?;
                        }
                        // Crash & restart LSP node itself while a Deferred payment is buffered!
                        6 => {
                            self.wait_tenant_idle(tenant_id)?;
                            self.runtime.crash_wallet(wallet);
                            self.evict_tenant_when_idle(tenant_id)?;
                            let _ = self.pay(
                                payer,
                                SendPaymentCommand {
                                    invoice: Some(inv.invoice_address),
                                    ..Default::default()
                                },
                            )?;
                            let buffered =
                                self.until("random LSP crash buffered payment", |s| {
                                    if s.lsp_delivery_now(payment_hash).is_some_and(|d| {
                                        matches!(d.status, LspPaymentDeliveryStatus::Deferred)
                                    }) {
                                        return Ok(Some(true));
                                    }
                                    if s.runtime.payment_status(payer, payment_hash)
                                        == Some(PaymentStatus::Failed)
                                    {
                                        return Ok(Some(false));
                                    }
                                    Ok(None)
                                })?;
                            if !buffered {
                                self.runtime.restart_wallet(wallet);
                                self.wait_wallet_online(wallet)?;
                                let _ = self.lsp_call(|reply| {
                                    LspServiceMessage::EnsureTenant(tenant_id.clone(), reply)
                                })?;
                                self.wait_tenant_channel_online(
                                    tenant_id,
                                    tenant_channels[wallet],
                                )?;
                                continue;
                            }
                            self.runtime.crash(lsp_node);
                            crashes_injected += 1;
                            lsp_crashes_injected += 1;
                            for _ in 0..4 {
                                self.step()?;
                            }
                            self.runtime.restart(lsp_node);
                            self.wait_lsp_ready()?;
                            self.runtime.restart_wallet(wallet);
                            self.wait_wallet_online(wallet)?;
                            let _ = self.lsp_call(|reply| {
                                LspServiceMessage::EnsureTenant(tenant_id.clone(), reply)
                            })?;
                            self.runtime.note(format_args!(
                                "lsp-random #{seq} LSP {} restarted with Deferred {payment_hash}",
                                NAMES[lsp_node]
                            ));
                        }
                        // Crash & restart LSP node mid-flight while hosted channel awaits signature!
                        7 => {
                            self.wait_tenant_idle(tenant_id)?;
                            self.runtime.wallets.borrow()[wallet]
                                .signing_paused
                                .set(true);
                            let _ = self.pay(
                                payer,
                                SendPaymentCommand {
                                    invoice: Some(inv.invoice_address),
                                    ..Default::default()
                                },
                            )?;
                            let reached =
                                self.until("random LSP mid-flight crash awaits signature", |s| {
                                    if s.tenant_any_channel_awaiting_signature(tenant_id) {
                                        return Ok(Some(true));
                                    }
                                    if s.runtime.payment_status(payer, payment_hash)
                                        == Some(PaymentStatus::Failed)
                                    {
                                        return Ok(Some(false));
                                    }
                                    Ok(None)
                                })?;
                            if !reached {
                                self.runtime.wallets.borrow()[wallet]
                                    .signing_paused
                                    .set(false);
                                continue;
                            }
                            self.runtime.crash(lsp_node);
                            crashes_injected += 1;
                            lsp_crashes_injected += 1;
                            for _ in 0..4 {
                                self.step()?;
                            }
                            self.runtime.restart(lsp_node);
                            self.wait_lsp_ready()?;
                            let _ = self.lsp_call(|reply| {
                                LspServiceMessage::EnsureTenant(tenant_id.clone(), reply)
                            })?;
                            self.runtime.wallets.borrow()[wallet]
                                .signing_paused
                                .set(false);
                            self.runtime.note(format_args!(
                                "lsp-random #{seq} LSP {} restarted mid-flight {payment_hash}",
                                NAMES[lsp_node]
                            ));
                        }
                        // Cancel hold invoice (either while Received or while Deferred!) -> fails upstream cleanly.
                        8 => {
                            let cancel_while_deferred = rng.random_bool(0.5);
                            let reached = if cancel_while_deferred {
                                self.wait_tenant_idle(tenant_id)?;
                                self.evict_tenant_when_idle(tenant_id)?;
                                let _ = self.pay(
                                    payer,
                                    SendPaymentCommand {
                                        invoice: Some(inv.invoice_address),
                                        ..Default::default()
                                    },
                                )?;
                                let buffered =
                                    self.until("random cancel-deferred payment buffered", |s| {
                                        if s.lsp_delivery_now(payment_hash).is_some_and(|d| {
                                            matches!(d.status, LspPaymentDeliveryStatus::Deferred)
                                        }) {
                                            return Ok(Some(true));
                                        }
                                        if s.runtime.payment_status(payer, payment_hash)
                                            == Some(PaymentStatus::Failed)
                                        {
                                            return Ok(Some(false));
                                        }
                                        Ok(None)
                                    })?;
                                let _ = self.lsp_call(|reply| {
                                    LspServiceMessage::EnsureTenant(tenant_id.clone(), reply)
                                })?;
                                buffered
                            } else {
                                let _ = self.pay(
                                    payer,
                                    SendPaymentCommand {
                                        invoice: Some(inv.invoice_address),
                                        ..Default::default()
                                    },
                                )?;
                                self.until("random cancel-received hold invoice received", |s| {
                                    if s.wallet_invoice_status_from_store(tenant_id, payment_hash)
                                        .unwrap_or(None)
                                        == Some(CkbInvoiceStatus::Received)
                                    {
                                        return Ok(Some(true));
                                    }
                                    if s.runtime.payment_status(payer, payment_hash)
                                        == Some(PaymentStatus::Failed)
                                    {
                                        return Ok(Some(false));
                                    }
                                    Ok(None)
                                })?
                            };
                            if !reached {
                                continue;
                            }
                            let _ =
                                self.wallet_call(wallet, |reply| WalletCommand::CancelInvoice {
                                    payment_hash,
                                    reply,
                                })?;
                            self.until("random cancelled hosted invoice fails upstream", |s| {
                                let payer_failed = s.runtime.payment_status(payer, payment_hash)
                                    == Some(PaymentStatus::Failed);
                                let delivery_failed =
                                    s.lsp_delivery_now(payment_hash).is_some_and(|d| {
                                        matches!(d.status, LspPaymentDeliveryStatus::Failed { .. })
                                    });
                                Ok((payer_failed && delivery_failed).then_some(()))
                            })?;
                            cancelled_invoices += 1;
                            self.runtime.note(format_args!(
                                "lsp-random #{seq} {}->{} cancel_invoice (deferred={cancel_while_deferred}) failed cleanly {payment_hash}",
                                NAMES[payer], WALLET_HOSTS[wallet]
                            ));
                            continue;
                        }
                        // SDK pre-persist crash: confirm() mutates memory, skips disk save, crashes!
                        9 => {
                            self.runtime.wallets.borrow()[wallet]
                                .sdk_fault
                                .set(Some(SdkSignerFault::SkipPersistAfterConfirmCrash));
                            let _ = self.pay(
                                payer,
                                SendPaymentCommand {
                                    invoice: Some(inv.invoice_address),
                                    ..Default::default()
                                },
                            )?;
                            let crashed =
                                self.until("SDK SkipPersistAfterConfirmCrash triggered", |s| {
                                    if !s.runtime.wallets.borrow()[wallet].online {
                                        return Ok(Some(true));
                                    }
                                    if s.runtime.payment_status(payer, payment_hash)
                                        == Some(PaymentStatus::Failed)
                                    {
                                        return Ok(Some(false));
                                    }
                                    Ok(None)
                                })?;
                            if !crashed {
                                self.runtime.wallets.borrow()[wallet].sdk_fault.set(None);
                                continue;
                            }
                            sdk_faults_injected += 1;
                            crashes_injected += 1;
                            self.runtime.restart_wallet(wallet);
                            self.wait_wallet_online(wallet)?;
                        }
                        // SDK post-persist pre-RPC crash: confirm() saves disk & nonces, crashes before RPC!
                        10 => {
                            self.runtime.wallets.borrow()[wallet]
                                .sdk_fault
                                .set(Some(SdkSignerFault::CrashAfterPersistBeforeSubmit));
                            let _ = self.pay(
                                payer,
                                SendPaymentCommand {
                                    invoice: Some(inv.invoice_address),
                                    ..Default::default()
                                },
                            )?;
                            let crashed =
                                self.until("SDK CrashAfterPersistBeforeSubmit triggered", |s| {
                                    if !s.runtime.wallets.borrow()[wallet].online {
                                        return Ok(Some(true));
                                    }
                                    if s.runtime.payment_status(payer, payment_hash)
                                        == Some(PaymentStatus::Failed)
                                    {
                                        return Ok(Some(false));
                                    }
                                    Ok(None)
                                })?;
                            if !crashed {
                                self.runtime.wallets.borrow()[wallet].sdk_fault.set(None);
                                continue;
                            }
                            sdk_faults_injected += 1;
                            crashes_injected += 1;
                            self.runtime.restart_wallet(wallet);
                            self.wait_wallet_online(wallet)?;
                        }
                        // Live Biscuit token revocation mid-flight -> SDK sees Unauthorized and auto-refreshes!
                        11 => {
                            self.wait_tenant_idle(tenant_id)?;
                            let prev_refreshes =
                                self.runtime.wallets.borrow()[wallet].token_refreshes;
                            self.runtime.wallets.borrow()[wallet]
                                .signing_paused
                                .set(true);
                            let _ = self.pay(
                                payer,
                                SendPaymentCommand {
                                    invoice: Some(inv.invoice_address),
                                    ..Default::default()
                                },
                            )?;
                            let reached =
                                self.until("random token-revoke awaits signature", |s| {
                                    if s.tenant_any_channel_awaiting_signature(tenant_id) {
                                        return Ok(Some(true));
                                    }
                                    if s.runtime.payment_status(payer, payment_hash)
                                        == Some(PaymentStatus::Failed)
                                    {
                                        return Ok(Some(false));
                                    }
                                    Ok(None)
                                })?;
                            if !reached {
                                self.runtime.wallets.borrow()[wallet]
                                    .signing_paused
                                    .set(false);
                                continue;
                            }
                            let pre_revoke_token = self
                                .wallet_call(wallet, |reply| WalletCommand::CurrentToken { reply })
                                .ok()
                                .flatten();
                            let live_sub_rx = if let Some(tok) = pre_revoke_token.as_deref() {
                                match self.lsp_subscribe_raw(
                                    Some(tok),
                                    r#"{"jsonrpc":"2.0","id":1,"method":"subscribe","params":["channel_signing"]}"#,
                                ) {
                                    Ok((resp, rx)) if !resp.contains("\"error\"") => Some(rx),
                                    _ => None,
                                }
                            } else {
                                None
                            };
                            let new_epoch = self.lsp_call(|reply| {
                                LspServiceMessage::RevokeTenantTokens(tenant_id.clone(), reply)
                            })?;
                            if let Some(mut sub_rx) = live_sub_rx {
                                self.until("live subscribe_raw torn down by RevocationWatch", |_| {
                                    loop {
                                        match sub_rx.try_recv() {
                                            Ok(_) => continue,
                                            Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                                                return Ok(Some(()));
                                            }
                                            Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {
                                                return Ok(None);
                                            }
                                        }
                                    }
                                })?;
                                if let Some(tok) = pre_revoke_token.as_deref() {
                                    ensure!(
                                        self.lsp_subscribe_raw(
                                            Some(tok),
                                            r#"{"jsonrpc":"2.0","id":2,"method":"subscribe","params":["channel_signing"]}"#,
                                        )
                                        .is_err(),
                                        "revoked token unexpectedly passed live subscribe_raw WS upgrade check"
                                    );
                                }
                                self.coverage.hit("lsp_live_subscribe_revocation_watch");
                            }
                            self.runtime.note(format_args!(
                                "lsp-random #{seq} revoked tokens for {} -> epoch={new_epoch}",
                                WALLET_HOSTS[wallet]
                            ));
                            self.runtime.wallets.borrow()[wallet]
                                .signing_paused
                                .set(false);
                            self.until("wallet refreshed revoked token", |s| {
                                Ok((s.runtime.wallets.borrow()[wallet].token_refreshes
                                    > prev_refreshes)
                                    .then_some(()))
                            })?;
                        }
                        // LSP SQLite DiskFault mid-delivery + abrupt power-loss WAL rollback!
                        12 => {
                            let disk_fault = match rng.random_range(0..4) {
                                0 => DiskFault::WriteIo,
                                1 => DiskFault::TornWrite,
                                2 => DiskFault::DiskFull,
                                _ => DiskFault::SyncIo,
                            };
                            self.runtime.disks[lsp_node].arm(disk_fault);
                            let _ = self.pay(
                                payer,
                                SendPaymentCommand {
                                    invoice: Some(inv.invoice_address),
                                    ..Default::default()
                                },
                            )?;
                            let fault_hit = self.until("LSP SQLite disk fault hit", |s| {
                                if s.runtime.disks[lsp_node].hit().is_some() {
                                    return Ok(Some(true));
                                }
                                if s.runtime.payment_status(payer, payment_hash)
                                    == Some(PaymentStatus::Failed)
                                {
                                    return Ok(Some(false));
                                }
                                Ok(None)
                            })?;
                            if !fault_hit {
                                self.runtime.disks[lsp_node].clear();
                                continue;
                            }
                            // Crash the node BEFORE clearing the simulated disk fault (matching
                            // `Injection::heal` for SQLite faults) so no in-flight panic on the
                            // damaged store races with `disk.clear()`, then restart cleanly.
                            for _ in 0..4 {
                                self.step()?;
                            }
                            let _ = self.runtime.disks[lsp_node].begin_power_loss();
                            self.runtime.crash(lsp_node);
                            let _ = self.runtime.disks[lsp_node].complete_power_loss();
                            self.runtime.disks[lsp_node].clear();
                            self.runtime.snapshot_offline_hold_deadlines(lsp_node);
                            self.runtime.restart(lsp_node);
                            lsp_crashes_injected += 1;
                            crashes_injected += 1;
                            self.wait_lsp_ready()?;
                            let _ = self.lsp_call(|reply| {
                                LspServiceMessage::EnsureTenant(tenant_id.clone(), reply)
                            })?;
                            let outcome = self.until(
                                "post-disk-fault delivery reaches terminal or Received",
                                |s| {
                                    if s.wallet_invoice_status_from_store(tenant_id, payment_hash)
                                        .unwrap_or(None)
                                        == Some(CkbInvoiceStatus::Received)
                                    {
                                        return Ok(Some(true));
                                    }
                                    if s.runtime.payment_status(payer, payment_hash)
                                        == Some(PaymentStatus::Failed)
                                    {
                                        return Ok(Some(false));
                                    }
                                    Ok(None)
                                },
                            )?;
                            self.runtime.note(format_args!(
                                "lsp-random #{seq} LSP SQLite {disk_fault:?} recovered received={outcome} {payment_hash}"
                            ));
                            if !outcome {
                                continue;
                            }
                        }
                        _ => {
                            if chaos && adv_rng.random_ratio(1, 3) {
                                self.arm_random_channel_tamper(wallet, &mut adv_rng);
                            }
                            let _ = self.pay(
                                payer,
                                SendPaymentCommand {
                                    invoice: Some(inv.invoice_address),
                                    ..Default::default()
                                },
                            )?;
                        }
                    }

                    let received = self.until("random inbound hold invoice received", |s| {
                        if s.wallet_invoice_status_from_store(tenant_id, payment_hash)
                            .unwrap_or(None)
                            == Some(CkbInvoiceStatus::Received)
                        {
                            return Ok(Some(true));
                        }
                        if s.runtime.payment_status(payer, payment_hash)
                            == Some(PaymentStatus::Failed)
                        {
                            return Ok(Some(false));
                        }
                        Ok(None)
                    })?;
                    if !received {
                        self.wallet_rpc(wallet).set_fault(None);
                        self.runtime.wallets.borrow()[wallet]
                            .sdk_policy
                            .borrow_mut()
                            .lsp_tamper = None;
                        self.wait_tenant_idle(tenant_id)?;
                        self.wait_tenant_channel_online(tenant_id, tenant_channels[wallet])?;
                        continue;
                    }
                    if let Some(before) = oversized_rejections_before {
                        let after = self.runtime.wallets.borrow()[wallet].sdk_rejections_verified;
                        ensure!(
                            after > before,
                            "SDK oversized snapshot tamper was armed but never rejected"
                        );
                        self.coverage
                            .record_fired("lsp_oversized_snapshot_rejected", after - before);
                    }
                    if chaos && rng.random_ratio(1, 3) {
                        self.wallet_rpc(wallet)
                            .set_fault(Some(LspRpcFault::DuplicateRequest {
                                method: Some("settle_invoice"),
                                copies: 2,
                                once: true,
                            }));
                        self.coverage.arm("lsp_rpc_duplicate");
                    }
                    self.wallet_call(wallet, |reply| WalletCommand::SettleInvoice {
                        payment_hash,
                        preimage,
                        reply,
                    })?;
                    self.until("random inbound payment succeeded", |s| {
                        let delivery_ok = s.lsp_delivery_now(payment_hash).is_some_and(|d| {
                            matches!(d.status, LspPaymentDeliveryStatus::Succeeded)
                        });
                        Ok((s.runtime.payment_status(payer, payment_hash)
                            == Some(PaymentStatus::Success)
                            && delivery_ok
                            && s.wallet_invoice_status_from_store(tenant_id, payment_hash)
                                .unwrap_or(None)
                                == Some(CkbInvoiceStatus::Paid))
                        .then_some(()))
                    })?;
                    succeeded += 1;
                    self.runtime.note(format_args!(
                        "lsp-random #{seq} {}->{} succeeded {payment_hash} amount={amount}",
                        NAMES[payer], WALLET_HOSTS[wallet]
                    ));
                }
                // 2: Hosted SDK wallet -> Any reachable public peer, including multi-hop routes.
                2 => {
                    let wallet = rng.random_range(0..2);
                    self.ensure_wallet_online(wallet)?;
                    let mut candidates = public_peers.clone();
                    candidates.shuffle(&mut rng);
                    let mut sent_to = None;
                    for payee in candidates {
                        if !self.runtime.node_available(payee) {
                            continue;
                        }
                        // A rejected candidate leaves an unpaid invoice. Give each candidate its
                        // own preimage so another candidate or the tenant fallback can settle safely.
                        let candidate_preimage =
                            Hash256::from(public_invoice_rng.random::<[u8; 32]>());
                        let candidate_hash: Hash256 =
                            HashAlgorithm::CkbHash.hash(candidate_preimage).into();
                        let payee_key = fnn::fiber::Privkey::from([(payee + 1) as u8; 32]);
                        let invoice = InvoiceBuilder::new(Currency::Fibd)
                            .amount(Some(amount))
                            .payment_hash(candidate_hash)
                            .payee_pub_key(self.runtime.peers[payee].into())
                            .allow_trampoline_routing(true)
                            .build_with_sign(|msg| {
                                secp256k1::SECP256K1.sign_ecdsa_recoverable(msg, &payee_key.0)
                            })?;
                        let invoice_str = invoice.to_string();
                        let mut reply = self.runtime.request(payee, |reply| {
                            FiberActorCommand::AddInvoice(invoice, Some(candidate_preimage), reply)
                        })?;
                        self.until("public payee invoice recorded", |_| {
                            receive(&mut reply)?.transpose().map_err(Into::into)
                        })?;

                        if chaos && rng.random_ratio(1, 2) {
                            self.wallet_rpc(wallet).set_fault(Some(
                                LspRpcFault::DuplicateRequest {
                                    method: Some("submit_channel_signature"),
                                    copies: 2,
                                    once: true,
                                },
                            ));
                            self.coverage.arm("lsp_rpc_duplicate");
                        }
                        if chaos && adv_rng.random_ratio(1, 3) {
                            self.arm_random_channel_tamper(wallet, &mut adv_rng);
                        }
                        if chaos {
                            self.maybe_arm_client_signer_attack(
                                wallet,
                                &mut client_adv_rng,
                                &client_attack_order,
                                bad_sig_before,
                                replay_before,
                                withhold_before,
                            );
                        }
                        match self.wallet_call(wallet, |reply| WalletCommand::SendPayment {
                            channel_id: tenant_channels[wallet],
                            invoice: invoice_str,
                            amount,
                            payment_hash: candidate_hash,
                            use_trampoline,
                            reply,
                        }) {
                            Ok(_) => {
                                sent_to = Some((payee, candidate_hash));
                                break;
                            }
                            Err(_) => {
                                self.wallet_rpc(wallet).set_fault(None);
                                self.runtime.wallets.borrow()[wallet]
                                    .sdk_policy
                                    .borrow_mut()
                                    .lsp_tamper = None;
                                continue;
                            }
                        }
                    }
                    if let Some((payee, payment_hash)) = sent_to {
                        let outcome =
                            self.until("random outbound tenant payment finalized", |s| {
                                let payee_paid =
                                    s.runtime.nodes.borrow()[payee].node.as_ref().and_then(
                                        |node| node.store.get_invoice_status(&payment_hash),
                                    ) == Some(CkbInvoiceStatus::Paid);
                                let status = s.wallet_payment_status_from_store(
                                    &tenant_ids[wallet],
                                    payment_hash,
                                );
                                if payee_paid && status == Some(PaymentStatus::Success) {
                                    return Ok(Some(PaymentStatus::Success));
                                }
                                if status == Some(PaymentStatus::Failed) {
                                    return Ok(Some(PaymentStatus::Failed));
                                }
                                Ok(None)
                            })?;
                        if outcome == PaymentStatus::Success {
                            succeeded += 1;
                            if use_trampoline {
                                self.coverage.hit("lsp_random_trampoline_payment");
                            }
                            self.runtime.note(format_args!(
                                "lsp-random #{seq} {}->{} succeeded {payment_hash} amount={amount}",
                                WALLET_HOSTS[wallet], NAMES[payee]
                            ));
                        } else {
                            self.wait_tenant_idle(&tenant_ids[wallet])?;
                            self.runtime.note(format_args!(
                                "lsp-random #{seq} {}->{} failed and refunded {payment_hash} amount={amount}",
                                WALLET_HOSTS[wallet], NAMES[payee]
                            ));
                        }
                    } else {
                        let to_wallet = 1 - wallet;
                        self.ensure_wallet_online(to_wallet)?;
                        let inv: InvoiceResult = self.wallet_call(to_wallet, |reply| {
                            WalletCommand::CreateHoldInvoice {
                                amount,
                                payment_hash,
                                preimage,
                                reply,
                            }
                        })?;
                        self.run_tenant_to_tenant_payment(
                            seq,
                            wallet,
                            to_wallet,
                            tenant_ids,
                            tenant_channels,
                            amount,
                            payment_hash,
                            preimage,
                            &inv.invoice_address,
                            use_trampoline,
                            chaos,
                            &mut rng,
                        )?;
                        succeeded += 1;
                    }
                }
                // 3: Hosted SDK wallet -> other Hosted SDK wallet via LSP!
                _ => {
                    let from_wallet = rng.random_range(0..2);
                    let to_wallet = 1 - from_wallet;
                    self.ensure_wallet_online(from_wallet)?;
                    self.ensure_wallet_online(to_wallet)?;
                    let inv: InvoiceResult =
                        self.wallet_call(to_wallet, |reply| WalletCommand::CreateHoldInvoice {
                            amount,
                            payment_hash,
                            preimage,
                            reply,
                        })?;
                    if chaos && adv_rng.random_ratio(1, 3) {
                        self.arm_random_channel_tamper(to_wallet, &mut adv_rng);
                    }
                    if chaos {
                        self.maybe_arm_client_signer_attack(
                            to_wallet,
                            &mut client_adv_rng,
                            &client_attack_order,
                            bad_sig_before,
                            replay_before,
                            withhold_before,
                        );
                    }
                    self.run_tenant_to_tenant_payment(
                        seq,
                        from_wallet,
                        to_wallet,
                        tenant_ids,
                        tenant_channels,
                        amount,
                        payment_hash,
                        preimage,
                        &inv.invoice_address,
                        use_trampoline,
                        chaos,
                        &mut rng,
                    )?;
                    succeeded += 1;
                }
            }
        }

        // Always clear adversarial SDK policies before concurrent wave / final drain.
        self.clear_sdk_policies();
        let rejections_after: u64 = self
            .runtime
            .wallets
            .borrow()
            .iter()
            .take(2)
            .map(|w| w.sdk_rejections_verified)
            .sum();
        self.coverage.add(
            "lsp_channel_tamper_rejected",
            rejections_after.saturating_sub(rejections_before),
        );

        let mut concurrent_payments = 0usize;
        if chaos {
            let (
                wave_count,
                wave_cancelled,
                wave_crashes,
                wave_sdk_faults,
                _wave_dups,
                _wave_drops,
            ) = self.run_random_lsp_concurrent_wave(
                seed,
                state,
                &public_peers,
                &mut rng,
                trampoline_rng.random_ratio(3, 10),
            )?;
            concurrent_payments = wave_count;
            succeeded += wave_count.saturating_sub(wave_cancelled);
            cancelled_invoices += wave_cancelled;
            crashes_injected += wave_crashes;
            sdk_faults_injected += wave_sdk_faults;

            let (shared_succeeded, shared_cancelled) =
                self.run_random_lsp_shared_hash_probe(seed, state, &public_peers)?;
            succeeded += shared_succeeded;
            cancelled_invoices += shared_cancelled;

            let (point_succeeded, point_cancelled, point_lsp_crashes) =
                self.run_random_lsp_protocol_points_probe(seed, state, &public_peers)?;
            succeeded += point_succeeded;
            cancelled_invoices += point_cancelled;
            lsp_crashes_injected += point_lsp_crashes;
            crashes_injected += point_lsp_crashes;

            self.run_random_lsp_lifecycle_probe(state, &public_peers, &mut rng)?;
            succeeded += 1;

            self.run_random_external_signer_force_close_probe(seed, state)?;
            self.run_random_hosted_udt_force_close_probe(seed, state)?;
        }
        let dups_after: u64 = (0..2).map(|w| self.wallet_rpc(w).duplicates_sent()).sum();
        let drops_after: u64 = (0..2).map(|w| self.wallet_rpc(w).responses_dropped()).sum();
        let duplicates_injected = dups_after.saturating_sub(dups_before) as usize;
        let responses_dropped = drops_after.saturating_sub(drops_before) as usize;
        if duplicates_injected > 0 {
            self.coverage
                .record_fired("lsp_rpc_duplicate", duplicates_injected as u64);
        }
        if responses_dropped > 0 {
            self.coverage
                .record_fired("lsp_rpc_drop_response", responses_dropped as u64);
        }

        self.clear_sdk_policies();
        for (wallet, &wallet_name) in WALLET_HOSTS.iter().enumerate().take(2) {
            self.ensure_wallet_online(wallet)?;
            self.wait_tenant_idle(&tenant_ids[wallet])?;
            let channels =
                self.wallet_call(wallet, |reply| WalletCommand::ListChannels { reply })?;
            ensure!(
                !channels.channels.is_empty(),
                "{wallet_name} lost its hosted channel"
            );
        }
        self.wait_payment_actor(lsp_node)?;
        let all_public: Vec<usize> = (0..public_nodes).collect();
        self.verify_lsp_indexes(&all_public, tenant_ids)?;
        let (
            bad_sig_delta,
            replay_delta,
            withhold_delta,
            nonce_audits_delta,
            token_refreshes,
            closing_sigs_applied,
        ) = {
            let wallets = self.runtime.wallets.borrow();
            for (idx, w) in wallets.iter().enumerate() {
                ensure!(
                    w.fatal_nonce_reuse.is_none(),
                    "MuSig2 nonce reuse recorded on {}: {:?}",
                    WALLET_HOSTS[idx],
                    w.fatal_nonce_reuse
                );
            }
            let bad_sig_after: u64 = wallets
                .iter()
                .take(2)
                .map(|w| w.malicious_sdk_bad_sig_rejected)
                .sum();
            let replay_after: u64 = wallets
                .iter()
                .take(2)
                .map(|w| w.malicious_sdk_replay_rejected)
                .sum();
            let withhold_after: u64 = wallets
                .iter()
                .take(2)
                .map(|w| w.malicious_sdk_withhold_handled)
                .sum();
            let nonce_audits_after: u64 = wallets.iter().map(|w| w.musig2_nonce_audits).sum();
            let token_refreshes: usize = wallets.iter().map(|w| w.token_refreshes as usize).sum();
            let closing_sigs_applied: usize = wallets
                .iter()
                .map(|w| w.closing_sigs_applied as usize)
                .sum();
            (
                bad_sig_after.saturating_sub(bad_sig_before),
                replay_after.saturating_sub(replay_before),
                withhold_after.saturating_sub(withhold_before),
                nonce_audits_after.saturating_sub(nonce_audits_before),
                token_refreshes,
                closing_sigs_applied,
            )
        };
        self.coverage
            .add("malicious_sdk_bad_sig_rejected", bad_sig_delta);
        self.coverage
            .add("malicious_sdk_replay_rejected", replay_delta);
        self.coverage
            .add("malicious_sdk_withhold_handled", withhold_delta);
        self.coverage
            .add("musig2_nonce_audit_checked", nonce_audits_delta);
        // Exercise PR #1798 #9 (runtime lease) & #10 (failed-opening half-crash cleanup) in Swarm.
        self.probe_lsp_runtime_lease_and_failed_opening_recovery(&state.tenant_ids)?;

        self.runtime.note(format_args!(
            "lsp-random reconciled payments={payments} succeeded={succeeded} concurrent={concurrent_payments} cancelled={cancelled_invoices} expired_long_offline={expired_long_offline} crashes={crashes_injected} lsp_crashes={lsp_crashes_injected} sdk_faults={sdk_faults_injected} token_refreshes={token_refreshes} closing_sigs={closing_sigs_applied} duplicates={duplicates_injected} responses_dropped={responses_dropped} bad_sig_rejected={bad_sig_delta} replay_rejected={replay_delta} withhold_handled={withhold_delta} musig2_nonce_audits={nonce_audits_delta}"
        ));
        Ok(RandomLspSummary {
            replacement_public_edge,
            payments,
            succeeded,
            cancelled_invoices,
            expired_long_offline,
            crashes_injected,
            lsp_crashes_injected,
            sdk_faults_injected,
            token_refreshes,
            closing_sigs_applied,
            duplicates_injected,
            responses_dropped,
            concurrent_payments,
            self_funded_watchtower: false,
        })
    }

    /// Lightweight cross-tenant shared-`payment_hash` probe in random LSP Swarm:
    /// two hosted tenants register hold invoices for the same `payment_hash` and receive
    /// trampoline payments from two distinct public payers either concurrently (active hold
    /// collision) or sequentially (settled-then-second-tenant collision).
    fn run_random_lsp_shared_hash_probe(
        &mut self,
        seed: u64,
        state: &RandomLspState,
        public_peers: &[usize],
    ) -> Result<(usize, usize)> {
        let lsp_node = state.lsp_node;
        let tenant_ids = &state.tenant_ids;
        let tenant_channels = &state.tenant_channels;
        let mut shared_rng = StdRng::seed_from_u64(seed ^ 0x7368_6172_6564_6861);

        for wallet in 0..2 {
            self.ensure_wallet_online(wallet)?;
            let _ = self.lsp_call(|reply| {
                LspServiceMessage::EnsureTenant(tenant_ids[wallet].clone(), reply)
            })?;
            self.wait_tenant_channel_online(&tenant_ids[wallet], tenant_channels[wallet])?;
            self.wait_tenant_idle(&tenant_ids[wallet])?;
        }

        let first_wallet = shared_rng.random_range(0..2);
        let second_wallet = 1 - first_wallet;
        let first_tenant = &tenant_ids[first_wallet];
        let second_tenant = &tenant_ids[second_wallet];

        let mut pre_bytes = [0u8; 32];
        shared_rng.fill(&mut pre_bytes);
        let preimage = Hash256::from(pre_bytes);
        let payment_hash: Hash256 = HashAlgorithm::CkbHash.hash(preimage).into();
        let amount_first = (shared_rng.random_range(100..=300) as u128) * 10_000_000;
        let amount_second = (shared_rng.random_range(100..=300) as u128) * 10_000_000;

        let inv_first: InvoiceResult =
            self.wallet_call(first_wallet, |reply| WalletCommand::CreateHoldInvoice {
                amount: amount_first,
                payment_hash,
                preimage,
                reply,
            })?;
        let inv_second: InvoiceResult =
            self.wallet_call(second_wallet, |reply| WalletCommand::CreateHoldInvoice {
                amount: amount_second,
                payment_hash,
                preimage,
                reply,
            })?;

        let mut candidates = public_peers.to_vec();
        candidates.shuffle(&mut shared_rng);
        let Some(payer_first) = self.pick_public_payer(&candidates, &inv_first.invoice_address)?
        else {
            return Ok((0, 0));
        };
        let remaining: Vec<usize> = candidates
            .into_iter()
            .filter(|&p| p != payer_first)
            .collect();
        if remaining.is_empty() {
            return Ok((0, 0));
        }

        let concurrent_collision = shared_rng.random_bool(0.5);
        let cancel_first = concurrent_collision && shared_rng.random_bool(0.5);

        let _ = self.pay(
            payer_first,
            SendPaymentCommand {
                invoice: Some(inv_first.invoice_address),
                ..Default::default()
            },
        )?;
        let first_received = self.until("shared-hash first tenant receives hold invoice", |s| {
            if s.wallet_invoice_status_from_store(first_tenant, payment_hash)
                .unwrap_or(None)
                == Some(CkbInvoiceStatus::Received)
            {
                return Ok(Some(true));
            }
            if s.runtime.payment_status(payer_first, payment_hash) == Some(PaymentStatus::Failed) {
                return Ok(Some(false));
            }
            Ok(None)
        })?;
        if !first_received {
            return Ok((0, 0));
        }

        let mut succeeded = 0usize;
        let mut cancelled = 0usize;

        if !concurrent_collision {
            // Sequential mode: settle first tenant before paying second tenant for the same hash.
            self.wallet_call(first_wallet, |reply| WalletCommand::SettleInvoice {
                payment_hash,
                preimage,
                reply,
            })?;
            self.until("shared-hash first tenant settles sequentially", |s| {
                let store = s.runtime.store(lsp_node)?;
                let lsp_store = store.namespaced(NodeNamespace::lsp_metadata());
                let delivery_ok =
                    fnn::lsp::LspPaymentDeliveryStore::list_lsp_payment_deliveries_by_payment_hash(
                        &lsp_store,
                        &payment_hash,
                    )
                    .unwrap_or_default()
                    .into_iter()
                    .any(|d| {
                        d.tenant_id == *first_tenant
                            && matches!(d.status, LspPaymentDeliveryStatus::Succeeded)
                    });
                Ok((s.runtime.payment_status(payer_first, payment_hash)
                    == Some(PaymentStatus::Success)
                    && delivery_ok
                    && s.wallet_invoice_status_from_store(first_tenant, payment_hash)
                        .unwrap_or(None)
                        == Some(CkbInvoiceStatus::Paid))
                .then_some(()))
            })?;
            succeeded += 1;
        }

        // Now select payer_second against post-payer_first balances and pay the second tenant for
        // the SAME payment_hash. If a candidate fails before reaching the LSP due to depleted
        // public-mesh liquidity, try the next candidate; fail loudly if the LSP delivery path
        // itself rejected the second tenant.
        let mut payer_second_delivered = None;
        let mut untried = remaining;
        while let Some(candidate) = self.pick_public_payer(&untried, &inv_second.invoice_address)? {
            untried.retain(|&p| p != candidate);
            let add_tlc_watch = self.runtime.trace.watch_matching("AddTlc");
            let _ = self.pay(
                candidate,
                SendPaymentCommand {
                    invoice: Some(inv_second.invoice_address.clone()),
                    ..Default::default()
                },
            )?;
            let delivered = self.until(
                "shared-hash second tenant receives hold invoice without cross-tenant interference",
                |s| {
                    if s.runtime.payment_status(candidate, payment_hash)
                        == Some(PaymentStatus::Failed)
                    {
                        let store = s.runtime.store(lsp_node)?;
                        let lsp_store = store.namespaced(NodeNamespace::lsp_metadata());
                        let delivery_recorded = fnn::lsp::LspPaymentDeliveryStore::list_lsp_payment_deliveries_by_payment_hash(
                            &lsp_store,
                            &payment_hash,
                        )
                        .unwrap_or_default()
                        .into_iter()
                        .any(|d| d.tenant_id == *second_tenant);
                        let lsp_recv_prefix = format!("{} receive from ", NAMES[lsp_node]);
                        let hash_tag = format!("payment={payment_hash}");
                        let lsp_received_add_tlc = add_tlc_watch.any(|line| {
                            line.contains(&lsp_recv_prefix) && line.contains(&hash_tag)
                        });
                        if delivery_recorded || lsp_received_add_tlc {
                            anyhow::bail!(
                                "cross-tenant shared-hash violation: second tenant {} payment {payment_hash} failed after reaching LSP (concurrent={concurrent_collision}, delivery_recorded={delivery_recorded}, lsp_received_add_tlc={lsp_received_add_tlc})",
                                WALLET_HOSTS[second_wallet]
                            );
                        }
                        return Ok(Some(false));
                    }
                    let status = s
                        .wallet_invoice_status_from_store(second_tenant, payment_hash)
                        .unwrap_or(None);
                    Ok((status == Some(CkbInvoiceStatus::Received)).then_some(true))
                },
            )?;
            if delivered {
                payer_second_delivered = Some(candidate);
                break;
            }
        }
        let Some(payer_second) = payer_second_delivered else {
            if concurrent_collision {
                self.wallet_call(first_wallet, |reply| WalletCommand::SettleInvoice {
                    payment_hash,
                    preimage,
                    reply,
                })?;
                self.until(
                    "shared-hash first tenant settles on public-route skip",
                    |s| {
                        Ok((s.runtime.payment_status(payer_first, payment_hash)
                            == Some(PaymentStatus::Success)
                            && s.wallet_invoice_status_from_store(first_tenant, payment_hash)
                                .unwrap_or(None)
                                == Some(CkbInvoiceStatus::Paid))
                        .then_some(()))
                    },
                )?;
                succeeded += 1;
            }
            self.wait_tenant_idle(first_tenant)?;
            self.wait_tenant_idle(second_tenant)?;
            self.assert_all_cold_tenants_channels_offline()?;
            return Ok((succeeded, cancelled));
        };
        self.wallet_call(second_wallet, |reply| WalletCommand::SettleInvoice {
            payment_hash,
            preimage,
            reply,
        })?;
        self.until("shared-hash second tenant settles", |s| {
            let store = s.runtime.store(lsp_node)?;
            let lsp_store = store.namespaced(NodeNamespace::lsp_metadata());
            let delivery_ok =
                fnn::lsp::LspPaymentDeliveryStore::list_lsp_payment_deliveries_by_payment_hash(
                    &lsp_store,
                    &payment_hash,
                )
                .unwrap_or_default()
                .into_iter()
                .any(|d| {
                    d.tenant_id == *second_tenant
                        && matches!(d.status, LspPaymentDeliveryStatus::Succeeded)
                });
            Ok((s.runtime.payment_status(payer_second, payment_hash)
                == Some(PaymentStatus::Success)
                && delivery_ok
                && s.wallet_invoice_status_from_store(second_tenant, payment_hash)
                    .unwrap_or(None)
                    == Some(CkbInvoiceStatus::Paid))
            .then_some(()))
        })?;
        succeeded += 1;

        if concurrent_collision {
            if cancel_first {
                let _ = self.wallet_call(first_wallet, |reply| WalletCommand::CancelInvoice {
                    payment_hash,
                    reply,
                })?;
                self.until("shared-hash first tenant cancel resolves cleanly", |s| {
                    Ok((s.runtime.payment_status(payer_first, payment_hash)
                        == Some(PaymentStatus::Failed))
                    .then_some(()))
                })?;
                cancelled += 1;
            } else {
                self.wallet_call(first_wallet, |reply| WalletCommand::SettleInvoice {
                    payment_hash,
                    preimage,
                    reply,
                })?;
                self.until("shared-hash first tenant settles concurrently", |s| {
                    Ok((s.runtime.payment_status(payer_first, payment_hash)
                        == Some(PaymentStatus::Success)
                        && s.wallet_invoice_status_from_store(first_tenant, payment_hash)
                            .unwrap_or(None)
                            == Some(CkbInvoiceStatus::Paid))
                    .then_some(()))
                })?;
                succeeded += 1;
            }
        }

        self.wait_tenant_idle(first_tenant)?;
        self.wait_tenant_idle(second_tenant)?;
        self.assert_all_cold_tenants_channels_offline()?;
        self.coverage.hit("lsp_random_shared_payment_hash");
        self.runtime.note(format_args!(
            "lsp-random shared-hash probe passed hash={payment_hash} concurrent={concurrent_collision} cancel_first={cancel_first}"
        ));
        Ok((succeeded, cancelled))
    }

    #[allow(clippy::type_complexity)]
    fn run_random_lsp_concurrent_wave(
        &mut self,
        seed: u64,
        state: &RandomLspState,
        public_peers: &[usize],
        rng: &mut StdRng,
        use_trampoline: bool,
    ) -> Result<(usize, usize, usize, usize, usize, usize)> {
        let lsp_node = state.lsp_node;
        let tenant_ids = &state.tenant_ids;
        let tenant_channels = &state.tenant_channels;
        self.wait_lsp_ready()?;
        for wallet in 0..2 {
            self.ensure_wallet_online(wallet)?;
            let _ = self.lsp_call(|reply| {
                LspServiceMessage::EnsureTenant(tenant_ids[wallet].clone(), reply)
            })?;
            self.wait_tenant_channel_online(&tenant_ids[wallet], tenant_channels[wallet])?;
        }

        // Submit 5 concurrent payments across SDK-0 (dual-channel) & SDK-1 before settling any:
        // - 2x Public -> SDK-0 (on primary + secondary channels)
        // - 2x Public -> SDK-1 (one settled, one cancelled via cancel_invoice)
        // - 1x SDK-0 -> SDK-1 (concurrent tenant-to-tenant)
        let mut inflight: Vec<(Option<usize>, usize, Hash256, Hash256, bool)> = Vec::new();
        let mut crashes = 0usize;
        let mut sdk_faults = 0usize;
        let wave_dups_before: u64 = (0..2).map(|w| self.wallet_rpc(w).duplicates_sent()).sum();
        let wave_drops_before: u64 = (0..2).map(|w| self.wallet_rpc(w).responses_dropped()).sum();
        let mut cancelled = 0usize;

        let targets = [
            (0usize, false),
            (0usize, false),
            (1usize, false),
            (1usize, true), // cancel_invoice while held!
        ];

        for (idx, &(wallet, will_cancel)) in targets.iter().enumerate() {
            let amount = (rng.random_range(120..=260) as u128) * 10_000_000;
            let mut pre_bytes = [0u8; 32];
            rng.fill(&mut pre_bytes);
            let preimage = Hash256::from(pre_bytes);
            let payment_hash: Hash256 = HashAlgorithm::CkbHash.hash(preimage).into();
            let inv: InvoiceResult =
                self.wallet_call(wallet, |reply| WalletCommand::CreateHoldInvoice {
                    amount,
                    payment_hash,
                    preimage,
                    reply,
                })?;
            let mut candidates = public_peers.to_vec();
            candidates.shuffle(rng);
            if let Some(payer) = self.pick_public_payer(&candidates, &inv.invoice_address)? {
                if idx == 0 {
                    self.wallet_rpc(wallet)
                        .set_fault(Some(LspRpcFault::DuplicateRequest {
                            method: Some("submit_channel_signature"),
                            copies: 2,
                            once: true,
                        }));
                    self.coverage.arm("lsp_rpc_duplicate");
                } else if idx == 2 {
                    self.wallet_rpc(wallet)
                        .set_fault(Some(LspRpcFault::DropResponseAfterCommit {
                            method: Some("submit_channel_signature"),
                            once: true,
                        }));
                    self.coverage.arm("lsp_rpc_drop_response");
                }
                let _ = self.pay(
                    payer,
                    SendPaymentCommand {
                        invoice: Some(inv.invoice_address),
                        ..Default::default()
                    },
                )?;
                inflight.push((Some(payer), wallet, payment_hash, preimage, will_cancel));
            }
        }

        // Concurrent tenant-to-tenant payment while inbound public payments are in flight.
        let t2t_amount = (rng.random_range(120..=260) as u128) * 10_000_000;
        let mut pre_bytes = [0u8; 32];
        rng.fill(&mut pre_bytes);
        let t2t_preimage = Hash256::from(pre_bytes);
        let t2t_hash: Hash256 = HashAlgorithm::CkbHash.hash(t2t_preimage).into();
        let t2t_inv: InvoiceResult =
            self.wallet_call(1, |reply| WalletCommand::CreateHoldInvoice {
                amount: t2t_amount,
                payment_hash: t2t_hash,
                preimage: t2t_preimage,
                reply,
            })?;
        let _: GetPaymentCommandResult =
            self.wallet_call(0, |reply| WalletCommand::SendPayment {
                channel_id: tenant_channels[0],
                invoice: t2t_inv.invoice_address,
                amount: t2t_amount,
                payment_hash: t2t_hash,
                use_trampoline,
                reply,
            })?;
        inflight.push((None, 1, t2t_hash, t2t_preimage, false));

        // Overlap live public-mesh Chaos (including LSP node crashes/restarts, partitions,
        // frame drops, SQLite faults, and adversarial P2P faults) with in-flight concurrent
        // LSP/SDK signing, a short SDK refusal window, an LSP JSON-RPC flood, and Byzantine tampering!
        let mut lsp_chaos = super::faults::Chaos::new(seed ^ 0x6c73_7063_6861_6f73)
            .with_adversarial(seed ^ 0x6c73_7063_6861_6f73)
            .with_storage_chaos(seed ^ 0x6c73_7063_6861_6f73);
        let _ = lsp_node;
        let lsp_wave_now = self.runtime.elapsed();
        lsp_chaos.begin_payment_wave(
            seed ^ 0x6c73_7063_6861_6f73,
            lsp_wave_now,
            lsp_wave_now + Duration::from_millis(220),
            inflight.len(),
        );
        self.chaos = Some(lsp_chaos);
        self.coverage.hit("public_chaos_during_lsp");

        let mut wave_adv_rng = StdRng::seed_from_u64(seed ^ 0x6164_7677_6176_6573);
        let refusal_target = if wave_adv_rng.random_bool(0.5) {
            RefusalTarget::Transition(ChannelSigningTransition::SendCommitmentSigned)
        } else {
            RefusalTarget::All
        };
        let refusals_before = self.runtime.wallets.borrow()[1].sdk_refusals_hit;
        self.runtime.wallets.borrow()[1]
            .sdk_policy
            .borrow_mut()
            .refusal = Some(refusal_target);

        let tamper_before = self.runtime.wallets.borrow()[1].sdk_rejections_verified;
        self.runtime.wallets.borrow()[1]
            .sdk_fault
            .set(Some(SdkSignerFault::TamperNextCommitmentBalance));

        // Arm an SDK post-persist pre-RPC crash on SDK-0 while concurrent payments are signing!
        self.runtime.wallets.borrow()[0]
            .sdk_fault
            .set(Some(SdkSignerFault::CrashAfterPersistBeforeSubmit));
        for _ in 0..20 {
            self.step()?;
            if !self.runtime.wallets.borrow()[0].online {
                break;
            }
        }
        if !self.runtime.wallets.borrow()[0].online {
            sdk_faults += 1;
            crashes += 1;
        } else {
            self.runtime.wallets.borrow()[0].sdk_fault.set(None);
            self.runtime.crash_wallet(0);
            crashes += 1;
        }
        for _ in 0..4 {
            self.step()?;
        }
        self.runtime.restart_wallet(0);
        self.wait_wallet_online(0)?;

        // Hold the short refusal window across ~100ms total while overlapping public mesh chaos,
        // then clear it so SDK-1 recovers cleanly without hanging or mutating state.
        let refusal_deadline = self.runtime.elapsed() + Duration::from_millis(100);
        while self.runtime.elapsed() < refusal_deadline
            && self.runtime.wallets.borrow()[1].sdk_refusals_hit == refusals_before
        {
            self.step()?;
        }
        self.runtime.wallets.borrow()[1]
            .sdk_policy
            .borrow_mut()
            .refusal = None;
        let refusals_hit = self.runtime.wallets.borrow()[1]
            .sdk_refusals_hit
            .saturating_sub(refusals_before);
        self.coverage.hit("lsp_short_refusal_window");
        self.coverage.add("lsp_short_refusal_hit", refusals_hit);

        // Fire a lightweight concurrent RpcFlood burst (12 MalformedJson + 8 ReplayedLastRegistration)
        // from SDK-2 against the live LSP server while concurrent payments & chaos are in flight.
        self.ensure_wallet_online(2)?;
        let malformed_report = self.wallet_call(2, |reply| WalletCommand::RpcFlood {
            spec: RpcFloodSpec {
                concurrency: 6,
                total_requests: 12,
                kind: RpcFloodKind::MalformedJson {
                    raw_payload: "{\"jsonrpc\":\"2.0\",\"method\":".to_owned(),
                },
            },
            reply,
        })?;
        ensure!(
            malformed_report.sent == 12 && malformed_report.ok == 0,
            "unexpected MalformedJson RpcFlood outcome during random chaos: {malformed_report:?}"
        );
        let replay_report = loop {
            match self.wallet_call(2, |reply| WalletCommand::RpcFlood {
                spec: RpcFloodSpec {
                    concurrency: 4,
                    total_requests: 8,
                    kind: RpcFloodKind::ReplayedLastRegistration,
                },
                reply,
            }) {
                Ok(report) => break report,
                Err(err)
                    if self.chaos.is_some() && err.to_string().contains("LSP host is offline") =>
                {
                    self.until("LSP host online before replay RpcFlood retry", |s| {
                        Ok(s.runtime.lsp_actor().is_ok().then_some(()))
                    })?;
                }
                Err(err) => return Err(err),
            }
        };
        ensure!(
            replay_report.sent == 8 && replay_report.ok == 0,
            "unexpected ReplayedLastRegistration RpcFlood outcome during random chaos: {replay_report:?}"
        );
        self.coverage.hit("lsp_rpc_flood_rejected");
        self.runtime.note(format_args!(
            "lsp-random concurrent RpcFlood rejected malformed={malformed_report:?} replay={replay_report:?} short_refusal_hits={refusals_hit}"
        ));

        // Ensure all adversarial policies are cleared before draining the concurrent wave.
        self.clear_sdk_policies();

        // Wait for concurrent public-mesh chaos to drain first, then restore the LSP and hosted
        // tenants (which may have gone cold if the LSP node restarted during chaos) before
        // expecting every in-flight payment to reach Received or Failed.
        self.until("concurrent public chaos drains", |s| {
            let chaos_drained = s
                .chaos
                .as_ref()
                .is_none_or(|c| c.quiescent(s.runtime.elapsed()));
            Ok(chaos_drained.then_some(()))
        })?;
        self.chaos.take();
        self.wait_lsp_ready()?;
        for wallet in 0..2 {
            self.ensure_wallet_online(wallet)?;
            let _ = self.lsp_call(|reply| {
                LspServiceMessage::EnsureTenant(tenant_ids[wallet].clone(), reply)
            })?;
            self.wait_tenant_channel_online(&tenant_ids[wallet], tenant_channels[wallet])?;
        }

        // Wait until every in-flight payment either reaches Received or failed cleanly under
        // public relay faults.
        self.until("all LSP/SDK hold invoices reach Received or Failed", |s| {
            let all_ready = inflight.iter().all(|&(payer, wallet, hash, _, _)| {
                let received = s
                    .wallet_invoice_status_from_store(&tenant_ids[wallet], hash)
                    .unwrap_or(None)
                    == Some(CkbInvoiceStatus::Received);
                let failed_in_transit = match payer {
                    Some(p) => s.runtime.payment_status(p, hash) == Some(PaymentStatus::Failed),
                    None => {
                        s.runtime.store(lsp_node).ok().and_then(|store| {
                            let tstore = store.namespaced(
                                fnn::store::NodeNamespace::hosted_tenant(tenant_ids[0].as_str()),
                            );
                            tstore
                                .get_payment_session(hash)
                                .map(|sess| sess.effective_status(&tstore))
                        }) == Some(PaymentStatus::Failed)
                    }
                };
                received || failed_in_transit
            });
            Ok(all_ready.then_some(()))
        })?;
        self.runtime.wallets.borrow()[1].sdk_fault.set(None);
        let tamper_after = self.runtime.wallets.borrow()[1].sdk_rejections_verified;
        self.coverage.add(
            "sdk_tamper_rejected",
            tamper_after.saturating_sub(tamper_before),
        );

        // Busy tenant with held TLCs / active deliveries MUST reject eviction!
        let sdk1_has_received = inflight.iter().any(|&(_, wallet, hash, _, _)| {
            wallet == 1
                && self
                    .wallet_invoice_status_from_store(&tenant_ids[1], hash)
                    .unwrap_or(None)
                    == Some(CkbInvoiceStatus::Received)
        });
        if sdk1_has_received {
            let busy_evict = self.lsp_call_raw(|reply| {
                LspServiceMessage::EvictTenant(tenant_ids[1].clone(), reply)
            })?;
            ensure!(
                busy_evict.is_err(),
                "EvictTenant unexpectedly evicted busy tenant SDK-1 with held concurrent payments"
            );
            self.coverage.hit("lsp_pending_delivery_evict_guarded");
        }

        let mut settled_or_cancelled = Vec::with_capacity(inflight.len());
        for &(payer, wallet, hash, preimage, will_cancel) in &inflight {
            let received = self
                .wallet_invoice_status_from_store(&tenant_ids[wallet], hash)
                .unwrap_or(None)
                == Some(CkbInvoiceStatus::Received);
            if !received {
                settled_or_cancelled.push((payer, wallet, hash, true));
                continue;
            }
            if will_cancel {
                let _ = self.wallet_call(wallet, |reply| WalletCommand::CancelInvoice {
                    payment_hash: hash,
                    reply,
                })?;
                cancelled += 1;
                settled_or_cancelled.push((payer, wallet, hash, true));
            } else {
                self.wallet_call(wallet, |reply| WalletCommand::SettleInvoice {
                    payment_hash: hash,
                    preimage,
                    reply,
                })?;
                settled_or_cancelled.push((payer, wallet, hash, false));
            }
        }
        let finalization = self.until("all concurrent LSP/SDK payments finalized", |s| {
            let all_done =
                settled_or_cancelled
                    .iter()
                    .all(|&(payer, wallet, hash, expect_failed)| {
                        if expect_failed {
                            let payer_failed = match payer {
                                Some(p) => {
                                    s.runtime.payment_status(p, hash) == Some(PaymentStatus::Failed)
                                }
                                None => {
                                    s.wallet_payment_status_from_store(&tenant_ids[0], hash)
                                        == Some(PaymentStatus::Failed)
                                }
                            };
                            let delivery_failed = s.lsp_delivery_now(hash).is_none_or(|d| {
                                matches!(d.status, LspPaymentDeliveryStatus::Failed { .. })
                            });
                            return payer_failed && delivery_failed;
                        }
                        let paid = s
                            .wallet_invoice_status_from_store(&tenant_ids[wallet], hash)
                            .unwrap_or(None)
                            == Some(CkbInvoiceStatus::Paid);
                        let payer_ok = match payer {
                            Some(public_payer) => {
                                s.runtime.payment_status(public_payer, hash)
                                    == Some(PaymentStatus::Success)
                                    && s.lsp_delivery_now(hash).is_some_and(|d| {
                                        matches!(d.status, LspPaymentDeliveryStatus::Succeeded)
                                    })
                            }
                            None => {
                                s.wallet_payment_status_from_store(&tenant_ids[0], hash)
                                    == Some(PaymentStatus::Success)
                            }
                        };
                        paid && payer_ok
                    });
            Ok(all_done.then_some(()))
        });
        if let Err(error) = finalization {
            for &(payer, wallet, hash, expect_failed) in &settled_or_cancelled {
                let invoice = self
                    .wallet_invoice_status_from_store(&tenant_ids[wallet], hash)
                    .unwrap_or(None);
                let payer_status = payer.and_then(|node| self.runtime.payment_status(node, hash));
                let wallet_status = self.wallet_payment_status_from_store(&tenant_ids[0], hash);
                let delivery = self.lsp_delivery_now(hash).map(|delivery| delivery.status);
                self.runtime.note(format_args!(
                    "lsp-random finalization stuck hash={hash:?} payer={payer:?} wallet={wallet} expect_failed={expect_failed} invoice={invoice:?} payer_status={payer_status:?} wallet_status={wallet_status:?} delivery={delivery:?}"
                ));
            }
            return Err(error);
        }
        if use_trampoline
            && self.wallet_payment_status_from_store(&tenant_ids[0], t2t_hash)
                == Some(PaymentStatus::Success)
        {
            self.coverage.hit("lsp_random_trampoline_payment");
        }

        let count = inflight.len();
        let duplicates = ((0..2)
            .map(|w| self.wallet_rpc(w).duplicates_sent())
            .sum::<u64>())
        .saturating_sub(wave_dups_before) as usize;
        let drops = ((0..2)
            .map(|w| self.wallet_rpc(w).responses_dropped())
            .sum::<u64>())
        .saturating_sub(wave_drops_before) as usize;
        self.runtime.note(format_args!(
            "lsp-random concurrent wave settled count={count} cancelled={cancelled} crashes={crashes} sdk_faults={sdk_faults} duplicates={duplicates} responses_dropped={drops}"
        ));
        Ok((count, cancelled, crashes, sdk_faults, duplicates, drops))
    }

    fn run_random_lsp_lifecycle_probe(
        &mut self,
        state: &RandomLspState,
        public_peers: &[usize],
        rng: &mut StdRng,
    ) -> Result<()> {
        let lsp_node = state.lsp_node;
        let tenant_ids = &state.tenant_ids;
        let tenant_channels = &state.tenant_channels;

        // Part A: Cold-tenant eviction churn (max_active_tenants=2 with 3 tenants).
        // Buffer a payment to cold SDK-2 while SDK-0 & SDK-1 occupy both active slots,
        // confirm capacity enforcement, evict idle SDK-1, wake SDK-2, and settle!
        self.ensure_wallet_online(2)?;
        self.wait_tenant_idle(&tenant_ids[1])?;
        let amount = 250 * 100_000_000u128;
        let mut pre_bytes = [0u8; 32];
        rng.fill(&mut pre_bytes);
        let preimage = Hash256::from(pre_bytes);
        let payment_hash: Hash256 = HashAlgorithm::CkbHash.hash(preimage).into();

        // Briefly swap SDK-1 -> SDK-2 to create the invoice, then return SDK-2 cold & SDK-1 hot.
        self.evict_tenant_when_idle(&tenant_ids[1])?;
        let _ =
            self.lsp_call(|reply| LspServiceMessage::EnsureTenant(tenant_ids[2].clone(), reply))?;
        let inv2: InvoiceResult =
            self.wallet_call(2, |reply| WalletCommand::CreateHoldInvoice {
                amount,
                payment_hash,
                preimage,
                reply,
            })?;
        self.wait_tenant_idle(&tenant_ids[2])?;
        self.evict_tenant_when_idle(&tenant_ids[2])?;
        let _ =
            self.lsp_call(|reply| LspServiceMessage::EnsureTenant(tenant_ids[1].clone(), reply))?;

        let mut untried = public_peers.to_vec();
        untried.shuffle(rng);
        let mut buffered_payer = None;
        while let Some(candidate) = self.pick_public_payer(&untried, &inv2.invoice_address)? {
            untried.retain(|&p| p != candidate);
            let add_tlc_watch = self.runtime.trace.watch_matching("AddTlc");
            let _ = self.pay(
                candidate,
                SendPaymentCommand {
                    invoice: Some(inv2.invoice_address.clone()),
                    ..Default::default()
                },
            )?;
            let buffered = self.until("cold SDK-2 payment buffered as Deferred", |s| {
                if s.lsp_delivery_now(payment_hash)
                    .is_some_and(|d| matches!(d.status, LspPaymentDeliveryStatus::Deferred))
                {
                    return Ok(Some(true));
                }
                if s.runtime.payment_status(candidate, payment_hash) == Some(PaymentStatus::Failed)
                {
                    let delivery_recorded = s.lsp_delivery_now(payment_hash).is_some();
                    let lsp_recv_prefix = format!("{} receive from ", NAMES[lsp_node]);
                    let hash_tag = format!("payment={payment_hash}");
                    let lsp_received_add_tlc = add_tlc_watch.any(|line| {
                        line.contains(&lsp_recv_prefix) && line.contains(&hash_tag)
                    });
                    if delivery_recorded || lsp_received_add_tlc {
                        anyhow::bail!(
                            "cold SDK-2 payment {payment_hash} failed after reaching LSP (delivery_recorded={delivery_recorded}, lsp_received_add_tlc={lsp_received_add_tlc})"
                        );
                    }
                    return Ok(Some(false));
                }
                Ok(None)
            })?;
            if buffered {
                buffered_payer = Some(candidate);
                break;
            }
        }
        // LSP-02: always exercise automatic LRU eviction of idle SDK-1 when all
        // `max_active_tenants = tenant_ids.len() - 1` non-SDK-2 slots are occupied and idle,
        // even if depleted public mesh liquidity skipped the buffered payment.
        let _ =
            self.lsp_call(|reply| LspServiceMessage::EnsureTenant(tenant_ids[1].clone(), reply))?;
        self.wait_tenant_idle(&tenant_ids[1])?;
        for (idx, tid) in tenant_ids.iter().enumerate() {
            if idx == 1 || idx == 2 {
                continue;
            }
            let _ = self.lsp_call(|reply| LspServiceMessage::EnsureTenant(tid.clone(), reply))?;
            self.wait_tenant_idle(tid)?;
        }
        let _ =
            self.lsp_call(|reply| LspServiceMessage::EnsureTenant(tenant_ids[2].clone(), reply))?;
        self.assert_all_cold_tenants_channels_offline()?;
        self.coverage.hit("lsp_random_auto_lru_eviction");
        if let Some(payer) = buffered_payer {
            self.until("woken SDK-2 receives buffered hold invoice", |s| {
                Ok((s
                    .wallet_invoice_status_from_store(&tenant_ids[2], payment_hash)
                    .unwrap_or(None)
                    == Some(CkbInvoiceStatus::Received))
                .then_some(()))
            })?;
            self.wallet_call(2, |reply| WalletCommand::SettleInvoice {
                payment_hash,
                preimage,
                reply,
            })?;
            self.until(
                "SDK-2 buffered payment succeeded after eviction churn",
                |s| {
                    Ok((s.runtime.payment_status(payer, payment_hash)
                        == Some(PaymentStatus::Success)
                        && s.lsp_delivery_now(payment_hash).is_some_and(|d| {
                            matches!(d.status, LspPaymentDeliveryStatus::Succeeded)
                        }))
                    .then_some(()))
                },
            )?;
            self.wait_tenant_idle(&tenant_ids[2])?;
            // Touch SDK-0 so SDK-2 is LRU, then re-activate SDK-1 via automatic LRU eviction.
            let _ = self
                .lsp_call(|reply| LspServiceMessage::EnsureTenant(tenant_ids[0].clone(), reply))?;
            let _ = self
                .lsp_call(|reply| LspServiceMessage::EnsureTenant(tenant_ids[1].clone(), reply))?;
            self.wait_tenant_channel_online(&tenant_ids[1], tenant_channels[1])?;
            self.runtime.note(format_args!(
                "lsp-random eviction-churn SDK-2 buffered payment settled {payment_hash}"
            ));
        }

        // Part B: Cooperative close (SendClosingSigned) of SDK-0's secondary channel while
        // keeping SDK-0's primary channel open and healthy!
        self.ensure_wallet_online(0)?;
        self.wait_tenant_idle(&tenant_ids[0])?;
        let prev_close_sigs = self.runtime.wallets.borrow()[0].closing_sigs_applied;
        self.wallet_rpc(0)
            .set_fault(Some(LspRpcFault::DuplicateRequest {
                method: Some("submit_channel_signature"),
                copies: 2,
                once: true,
            }));
        self.wallet_call(0, |reply| WalletCommand::CooperativeClose {
            channel_id: state.secondary_channel_0,
            fee_rate: 1_000,
            reply,
        })?;
        self.until(
            "SDK-0 cooperative close signed (SendClosingSigned) and confirmed on-chain",
            |s| {
                let closed_on_lsp = s
                    .runtime
                    .channel(lsp_node, &state.secondary_channel_0)
                    .is_some_and(|st| {
                        matches!(st.state, ChannelState::Closed(flags) if flags.contains(CloseFlags::COOPERATIVE))
                    });
                let signed = s.runtime.wallets.borrow()[0].closing_sigs_applied > prev_close_sigs;
                Ok((closed_on_lsp && signed).then_some(()))
            },
        )?;
        self.wait_tenant_channel_online(&tenant_ids[0], tenant_channels[0])?;
        self.assert_all_cold_tenants_channels_offline()?;
        self.runtime.note(format_args!(
            "lsp-random cooperative-close SendClosingSigned closed secondary channel {} while primary {} stayed online",
            state.secondary_channel_0, tenant_channels[0]
        ));
        Ok(())
    }

    /// Seeded chaos probe exercising the 6 LSP/tenant persistence crash boundaries
    /// (`LspDispatching`, `LspSettlingUpstream`, `LspInvoiceRegistered`,
    /// `LspDispatchBeforeInFlight`, `InvoiceCancelledBeforeLspNotify`, and
    /// `OpenTenantChannelSplitWrite`). Selects 1-2 points per seed from a domain-separated
    /// RNG stream, crashes & restarts `lsp_node` on hit, re-ensures active tenants, and
    /// verifies durable recovery with zero duplicate deliveries and exact settlement/cancellation.
    fn run_random_lsp_protocol_points_probe(
        &mut self,
        seed: u64,
        state: &RandomLspState,
        public_peers: &[usize],
    ) -> Result<(usize, usize, usize)> {
        use super::faults::{Fault, ProtocolPoint};
        use fnn::fiber::channel::ChannelOpenRecordStore;

        const LSP_POINTS: [ProtocolPoint; 6] = [
            ProtocolPoint::LspDispatching,
            ProtocolPoint::LspSettlingUpstream,
            ProtocolPoint::LspInvoiceRegistered,
            ProtocolPoint::LspDispatchBeforeInFlight,
            ProtocolPoint::InvoiceCancelledBeforeLspNotify,
            ProtocolPoint::OpenTenantChannelSplitWrite,
        ];

        let lsp_node = state.lsp_node;
        let tenant_ids = &state.tenant_ids;
        let tenant_channels = &state.tenant_channels;

        let mut point_rng = StdRng::seed_from_u64(seed ^ 0x6c73_7070_6f69_6e74);
        let mut order = LSP_POINTS;
        order.shuffle(&mut point_rng);
        let pick_count = point_rng.random_range(1..=2);

        let mut succeeded = 0usize;
        let mut cancelled = 0usize;
        let mut lsp_crashes = 0usize;

        for &point in &order[..pick_count] {
            let wallet = point_rng.random_range(0..2);
            let tenant_id = &tenant_ids[wallet];
            self.ensure_wallet_online(wallet)?;
            self.wait_tenant_idle(tenant_id)?;
            self.wait_tenant_channel_online(tenant_id, tenant_channels[wallet])?;

            let amount = (point_rng.random_range(100..=350) as u128) * 10_000_000;
            let mut pre_bytes = [0u8; 32];
            point_rng.fill(&mut pre_bytes);
            let preimage = Hash256::from(pre_bytes);
            let payment_hash: Hash256 = HashAlgorithm::CkbHash.hash(preimage).into();

            match point {
                ProtocolPoint::LspInvoiceRegistered => {
                    self.coverage.arm("pause:LspInvoiceRegistered");
                    let inv_pause = Fault::ProtocolPause {
                        node: lsp_node,
                        channel: payment_hash,
                        point: ProtocolPoint::LspInvoiceRegistered,
                        preceding_hits: 0,
                    }
                    .inject(&mut self.runtime)?;
                    let (inv_tx, mut inv_rx) = oneshot::channel();
                    self.runtime.wallets.borrow()[wallet]
                        .commands
                        .as_ref()
                        .with_context(|| format!("{} offline", WALLET_HOSTS[wallet]))?
                        .send(WalletCommand::CreateHoldInvoice {
                            amount,
                            payment_hash,
                            preimage,
                            reply: inv_tx,
                        })
                        .map_err(|_| anyhow!("{} closed", WALLET_HOSTS[wallet]))?;
                    let hit = self.until(
                        "random LSP hits LspInvoiceRegistered dual-write boundary",
                        |s| {
                            if inv_pause.hit(&s.runtime) {
                                return Ok(Some(true));
                            }
                            match inv_rx.try_recv() {
                                Ok(_) | Err(oneshot::error::TryRecvError::Closed) => {
                                    Ok(Some(false))
                                }
                                Err(oneshot::error::TryRecvError::Empty) => Ok(None),
                            }
                        },
                    )?;
                    if !hit {
                        inv_pause.heal(&mut self.runtime);
                        continue;
                    }
                    self.coverage.record_fired("pause:LspInvoiceRegistered", 1);
                    self.coverage.hit("lsp_random_protocol_point");
                    self.runtime.crash(lsp_node);
                    inv_pause.heal(&mut self.runtime);
                    lsp_crashes += 1;
                    self.restart_lsp_after_protocol_point_crash(
                        lsp_node,
                        tenant_ids,
                        tenant_channels,
                    )?;
                    self.until(
                        "interrupted CreateHoldInvoice reports LSP crash failure",
                        |_| match inv_rx.try_recv() {
                            Ok(Ok(_)) => anyhow::bail!(
                                "interrupted CreateHoldInvoice unexpectedly succeeded across LspInvoiceRegistered crash"
                            ),
                            Ok(Err(_)) | Err(oneshot::error::TryRecvError::Closed) => Ok(Some(())),
                            Err(oneshot::error::TryRecvError::Empty) => Ok(None),
                        },
                    )?;
                    ensure!(
                        self.wallet_invoice_status_from_store(tenant_id, payment_hash)?
                            .is_none(),
                        "torn LspInvoiceRegistered crash should leave tenant store without {payment_hash} before retry"
                    );
                    let retried: InvoiceResult =
                        self.wallet_call(wallet, |reply| WalletCommand::CreateHoldInvoice {
                            amount,
                            payment_hash,
                            preimage,
                            reply,
                        })?;
                    ensure!(
                        self.wallet_invoice_status_from_store(tenant_id, payment_hash)?
                            == Some(CkbInvoiceStatus::Open),
                        "retried CreateHoldInvoice did not recover torn LspInvoiceRegistered state for {payment_hash}"
                    );
                    let mut candidates = public_peers.to_vec();
                    candidates.shuffle(&mut point_rng);
                    if let Some(payer) =
                        self.pick_public_payer(&candidates, &retried.invoice_address)?
                    {
                        let sent = self.pay(
                            payer,
                            SendPaymentCommand {
                                invoice: Some(retried.invoice_address),
                                ..Default::default()
                            },
                        )?;
                        ensure!(sent == payment_hash);
                        let received = self.until(
                            "recovered LspInvoiceRegistered hold invoice received",
                            |s| {
                                if s.wallet_invoice_status_from_store(tenant_id, payment_hash)
                                    .unwrap_or(None)
                                    == Some(CkbInvoiceStatus::Received)
                                {
                                    return Ok(Some(true));
                                }
                                if s.runtime.payment_status(payer, payment_hash)
                                    == Some(PaymentStatus::Failed)
                                {
                                    return Ok(Some(false));
                                }
                                Ok(None)
                            },
                        )?;
                        if received {
                            self.wallet_call(wallet, |reply| WalletCommand::SettleInvoice {
                                payment_hash,
                                preimage,
                                reply,
                            })?;
                            self.until("recovered LspInvoiceRegistered payment succeeded", |s| {
                                let payer_ok = s.runtime.payment_status(payer, payment_hash)
                                    == Some(PaymentStatus::Success);
                                let delivery_ok =
                                    s.lsp_delivery_now(payment_hash).is_some_and(|d| {
                                        matches!(d.status, LspPaymentDeliveryStatus::Succeeded)
                                    });
                                let inv_ok = s
                                    .wallet_invoice_status_from_store(tenant_id, payment_hash)
                                    .unwrap_or(None)
                                    == Some(CkbInvoiceStatus::Paid);
                                Ok((payer_ok && delivery_ok && inv_ok).then_some(()))
                            })?;
                            self.verify_single_lsp_delivery(lsp_node, tenant_id, payment_hash)?;
                            succeeded += 1;
                        }
                    }
                    self.runtime.note(format_args!(
                        "lsp-random protocol-point LspInvoiceRegistered recovered {payment_hash} on {}",
                        WALLET_HOSTS[wallet]
                    ));
                }

                ProtocolPoint::LspDispatching | ProtocolPoint::LspDispatchBeforeInFlight => {
                    let point_label = if matches!(point, ProtocolPoint::LspDispatching) {
                        "pause:LspDispatching"
                    } else {
                        "pause:LspDispatchBeforeInFlight"
                    };
                    let inv: InvoiceResult =
                        self.wallet_call(wallet, |reply| WalletCommand::CreateHoldInvoice {
                            amount,
                            payment_hash,
                            preimage,
                            reply,
                        })?;
                    let mut candidates = public_peers.to_vec();
                    candidates.shuffle(&mut point_rng);
                    let Some(payer) = self.pick_public_payer(&candidates, &inv.invoice_address)?
                    else {
                        continue;
                    };
                    self.coverage.arm(point_label);
                    let pause = Fault::ProtocolPause {
                        node: lsp_node,
                        channel: payment_hash,
                        point,
                        preceding_hits: 0,
                    }
                    .inject(&mut self.runtime)?;
                    let sent = self.pay(
                        payer,
                        SendPaymentCommand {
                            invoice: Some(inv.invoice_address),
                            ..Default::default()
                        },
                    )?;
                    ensure!(sent == payment_hash);
                    let hit = self.until("random LSP hits dispatch dual-write boundary", |s| {
                        if pause.hit(&s.runtime) {
                            return Ok(Some(true));
                        }
                        if s.runtime.payment_status(payer, payment_hash)
                            == Some(PaymentStatus::Failed)
                            || s.wallet_invoice_status_from_store(tenant_id, payment_hash)
                                .unwrap_or(None)
                                == Some(CkbInvoiceStatus::Received)
                        {
                            return Ok(Some(false));
                        }
                        Ok(None)
                    })?;
                    if !hit {
                        pause.heal(&mut self.runtime);
                        if self
                            .wallet_invoice_status_from_store(tenant_id, payment_hash)
                            .unwrap_or(None)
                            == Some(CkbInvoiceStatus::Received)
                        {
                            self.wallet_call(wallet, |reply| WalletCommand::SettleInvoice {
                                payment_hash,
                                preimage,
                                reply,
                            })?;
                            self.until("unhit dispatch payment settled cleanly", |s| {
                                Ok((s.runtime.payment_status(payer, payment_hash)
                                    == Some(PaymentStatus::Success))
                                .then_some(()))
                            })?;
                            succeeded += 1;
                        }
                        continue;
                    }
                    self.coverage.record_fired(point_label, 1);
                    self.coverage.hit("lsp_random_protocol_point");
                    self.runtime.crash(lsp_node);
                    pause.heal(&mut self.runtime);
                    lsp_crashes += 1;
                    self.restart_lsp_after_protocol_point_crash(
                        lsp_node,
                        tenant_ids,
                        tenant_channels,
                    )?;
                    let received = self.until(
                        "wallet receives hold invoice after LSP dispatch crash recovery",
                        |s| {
                            if s.wallet_invoice_status_from_store(tenant_id, payment_hash)
                                .unwrap_or(None)
                                == Some(CkbInvoiceStatus::Received)
                            {
                                return Ok(Some(true));
                            }
                            if s.runtime.payment_status(payer, payment_hash)
                                == Some(PaymentStatus::Failed)
                            {
                                return Ok(Some(false));
                            }
                            Ok(None)
                        },
                    )?;
                    if received {
                        self.wallet_call(wallet, |reply| WalletCommand::SettleInvoice {
                            payment_hash,
                            preimage,
                            reply,
                        })?;
                        self.until(
                            "payment settles cleanly after LSP dispatch crash recovery",
                            |s| {
                                let payer_ok = s.runtime.payment_status(payer, payment_hash)
                                    == Some(PaymentStatus::Success);
                                let delivery_ok =
                                    s.lsp_delivery_now(payment_hash).is_some_and(|d| {
                                        matches!(d.status, LspPaymentDeliveryStatus::Succeeded)
                                    });
                                let inv_ok = s
                                    .wallet_invoice_status_from_store(tenant_id, payment_hash)
                                    .unwrap_or(None)
                                    == Some(CkbInvoiceStatus::Paid);
                                Ok((payer_ok && delivery_ok && inv_ok).then_some(()))
                            },
                        )?;
                        self.verify_single_lsp_delivery(lsp_node, tenant_id, payment_hash)?;
                        succeeded += 1;
                    }
                    self.runtime.note(format_args!(
                        "lsp-random protocol-point {point:?} recovered {payment_hash} received={received} on {}",
                        WALLET_HOSTS[wallet]
                    ));
                }

                ProtocolPoint::LspSettlingUpstream => {
                    let inv: InvoiceResult =
                        self.wallet_call(wallet, |reply| WalletCommand::CreateHoldInvoice {
                            amount,
                            payment_hash,
                            preimage,
                            reply,
                        })?;
                    let mut candidates = public_peers.to_vec();
                    candidates.shuffle(&mut point_rng);
                    let Some(payer) = self.pick_public_payer(&candidates, &inv.invoice_address)?
                    else {
                        continue;
                    };
                    let sent = self.pay(
                        payer,
                        SendPaymentCommand {
                            invoice: Some(inv.invoice_address),
                            ..Default::default()
                        },
                    )?;
                    ensure!(sent == payment_hash);
                    let received =
                        self.until("hold invoice received before LspSettlingUpstream", |s| {
                            if s.wallet_invoice_status_from_store(tenant_id, payment_hash)
                                .unwrap_or(None)
                                == Some(CkbInvoiceStatus::Received)
                            {
                                return Ok(Some(true));
                            }
                            if s.runtime.payment_status(payer, payment_hash)
                                == Some(PaymentStatus::Failed)
                            {
                                return Ok(Some(false));
                            }
                            Ok(None)
                        })?;
                    if !received {
                        self.wallet_rpc(wallet).set_fault(None);
                        self.runtime.wallets.borrow()[wallet]
                            .sdk_policy
                            .borrow_mut()
                            .lsp_tamper = None;
                        self.wait_tenant_idle(tenant_id)?;
                        self.wait_tenant_channel_online(tenant_id, tenant_channels[wallet])?;
                        continue;
                    }
                    self.coverage.arm("pause:LspSettlingUpstream");
                    let settle_pause = Fault::ProtocolPause {
                        node: lsp_node,
                        channel: payment_hash,
                        point: ProtocolPoint::LspSettlingUpstream,
                        preceding_hits: 0,
                    }
                    .inject(&mut self.runtime)?;
                    if let Err(err) =
                        self.wallet_call(wallet, |reply| WalletCommand::SettleInvoice {
                            payment_hash,
                            preimage,
                            reply,
                        })
                    {
                        settle_pause.heal(&mut self.runtime);
                        return Err(err).context("LspSettlingUpstream SettleInvoice failed");
                    }
                    let hit = self.until(
                        "random LSP hits LspSettlingUpstream dual-write boundary",
                        |s| {
                            if settle_pause.hit(&s.runtime) {
                                return Ok(Some(true));
                            }
                            if s.runtime.payment_status(payer, payment_hash)
                                == Some(PaymentStatus::Success)
                            {
                                return Ok(Some(false));
                            }
                            Ok(None)
                        },
                    )?;
                    if !hit {
                        settle_pause.heal(&mut self.runtime);
                        succeeded += 1;
                        continue;
                    }
                    self.coverage.record_fired("pause:LspSettlingUpstream", 1);
                    self.coverage.hit("lsp_random_protocol_point");
                    self.runtime.crash(lsp_node);
                    settle_pause.heal(&mut self.runtime);
                    lsp_crashes += 1;
                    self.restart_lsp_after_protocol_point_crash(
                        lsp_node,
                        tenant_ids,
                        tenant_channels,
                    )?;
                    self.until(
                        "payment settles upstream after LspSettlingUpstream crash recovery",
                        |s| {
                            let payer_ok = s.runtime.payment_status(payer, payment_hash)
                                == Some(PaymentStatus::Success);
                            let delivery_ok = s.lsp_delivery_now(payment_hash).is_some_and(|d| {
                                matches!(d.status, LspPaymentDeliveryStatus::Succeeded)
                            });
                            let inv_ok = s
                                .wallet_invoice_status_from_store(tenant_id, payment_hash)
                                .unwrap_or(None)
                                == Some(CkbInvoiceStatus::Paid);
                            Ok((payer_ok && delivery_ok && inv_ok).then_some(()))
                        },
                    )?;
                    self.verify_single_lsp_delivery(lsp_node, tenant_id, payment_hash)?;
                    succeeded += 1;
                    self.runtime.note(format_args!(
                        "lsp-random protocol-point LspSettlingUpstream recovered {payment_hash} on {}",
                        WALLET_HOSTS[wallet]
                    ));
                }

                ProtocolPoint::InvoiceCancelledBeforeLspNotify => {
                    let inv: InvoiceResult =
                        self.wallet_call(wallet, |reply| WalletCommand::CreateHoldInvoice {
                            amount,
                            payment_hash,
                            preimage,
                            reply,
                        })?;
                    let mut candidates = public_peers.to_vec();
                    candidates.shuffle(&mut point_rng);
                    let Some(payer) = self.pick_public_payer(&candidates, &inv.invoice_address)?
                    else {
                        continue;
                    };
                    let sent = self.pay(
                        payer,
                        SendPaymentCommand {
                            invoice: Some(inv.invoice_address),
                            ..Default::default()
                        },
                    )?;
                    ensure!(sent == payment_hash);
                    let received = self.until(
                        "hold invoice received before InvoiceCancelledBeforeLspNotify",
                        |s| {
                            if s.wallet_invoice_status_from_store(tenant_id, payment_hash)
                                .unwrap_or(None)
                                == Some(CkbInvoiceStatus::Received)
                            {
                                return Ok(Some(true));
                            }
                            if s.runtime.payment_status(payer, payment_hash)
                                == Some(PaymentStatus::Failed)
                            {
                                return Ok(Some(false));
                            }
                            Ok(None)
                        },
                    )?;
                    if !received {
                        self.wallet_rpc(wallet).set_fault(None);
                        self.runtime.wallets.borrow()[wallet]
                            .sdk_policy
                            .borrow_mut()
                            .lsp_tamper = None;
                        self.wait_tenant_idle(tenant_id)?;
                        self.wait_tenant_channel_online(tenant_id, tenant_channels[wallet])?;
                        continue;
                    }
                    self.coverage.arm("pause:InvoiceCancelledBeforeLspNotify");
                    let cancel_pause = Fault::ProtocolPause {
                        node: lsp_node,
                        channel: payment_hash,
                        point: ProtocolPoint::InvoiceCancelledBeforeLspNotify,
                        preceding_hits: 0,
                    }
                    .inject(&mut self.runtime)?;
                    let (cancel_tx, mut cancel_rx) = oneshot::channel();
                    self.runtime.wallets.borrow()[wallet]
                        .commands
                        .as_ref()
                        .with_context(|| format!("{} offline", WALLET_HOSTS[wallet]))?
                        .send(WalletCommand::CancelInvoice {
                            payment_hash,
                            reply: cancel_tx,
                        })
                        .map_err(|_| anyhow!("{} closed", WALLET_HOSTS[wallet]))?;
                    let hit = self.until(
                        "random LSP hits InvoiceCancelledBeforeLspNotify dual-write boundary",
                        |s| {
                            if cancel_pause.hit(&s.runtime) {
                                return Ok(Some(true));
                            }
                            if s.runtime.payment_status(payer, payment_hash)
                                == Some(PaymentStatus::Failed)
                            {
                                return Ok(Some(false));
                            }
                            Ok(None)
                        },
                    )?;
                    if !hit {
                        cancel_pause.heal(&mut self.runtime);
                        cancelled += 1;
                        continue;
                    }
                    self.coverage
                        .record_fired("pause:InvoiceCancelledBeforeLspNotify", 1);
                    self.coverage.hit("lsp_random_protocol_point");
                    self.runtime.crash(lsp_node);
                    cancel_pause.heal(&mut self.runtime);
                    lsp_crashes += 1;
                    self.restart_lsp_after_protocol_point_crash(
                        lsp_node,
                        tenant_ids,
                        tenant_channels,
                    )?;
                    let _ = self.until("interrupted cancel_invoice completes or fails", |_| {
                        match cancel_rx.try_recv() {
                            Ok(_) | Err(oneshot::error::TryRecvError::Closed) => Ok(Some(())),
                            Err(oneshot::error::TryRecvError::Empty) => Ok(None),
                        }
                    });
                    self.until(
                        "payment fails cleanly upstream after InvoiceCancelledBeforeLspNotify crash recovery",
                        |s| {
                            let payer_failed = s.runtime.payment_status(payer, payment_hash)
                                == Some(PaymentStatus::Failed);
                            let delivery_failed =
                                s.lsp_delivery_now(payment_hash).is_some_and(|d| {
                                    matches!(d.status, LspPaymentDeliveryStatus::Failed { .. })
                                });
                            Ok((payer_failed && delivery_failed).then_some(()))
                        },
                    )?;
                    self.verify_single_lsp_delivery(lsp_node, tenant_id, payment_hash)?;
                    cancelled += 1;
                    self.runtime.note(format_args!(
                        "lsp-random protocol-point InvoiceCancelledBeforeLspNotify recovered {payment_hash} on {}",
                        WALLET_HOSTS[wallet]
                    ));
                }

                ProtocolPoint::OpenTenantChannelSplitWrite => {
                    let statuses = self.lsp_call(LspServiceMessage::ListTenants)?;
                    let tenant_pubkey = statuses
                        .iter()
                        .find(|s| &s.record.tenant_id == tenant_id)
                        .map(|s| s.record.tenant_pubkey)
                        .with_context(|| format!("missing HostedTenantStatus for {tenant_id}"))?;
                    let bearer_token = self
                        .wallet_call(wallet, |reply| WalletCommand::CurrentToken { reply })?
                        .with_context(|| {
                            format!("missing bearer token for {}", WALLET_HOSTS[wallet])
                        })?;
                    let mut root_seed = [0u8; 32];
                    point_rng.fill(&mut root_seed);
                    let material = tokio::runtime::Builder::new_current_thread()
                        .build()
                        .context("build helper runtime for OpenTenantChannelSplitWrite")?
                        .block_on(async {
                            let root_key = fiber_lsp_sdk::RootKey::import(root_seed)
                                .map_err(|err| anyhow!("import synthetic root key: {err}"))?;
                            let store = fiber_lsp_sdk::MemoryStore::default();
                            let root = fiber_lsp_sdk::RootSigner::create(root_key, store)
                                .await
                                .map_err(|err| anyhow!("create synthetic RootSigner: {err}"))?;
                            let ch = root
                                .create_channel()
                                .await
                                .map_err(|err| anyhow!("create synthetic channel signer: {err}"))?;
                            ch.channel_open_material(false)
                                .await
                                .map_err(|err| anyhow!("derive channel_open_material: {err}"))
                        })?;
                    let tlc_pub: fnn::fiber::Pubkey = material.base_public_keys.tlc_base_key;
                    let mut temp_preimage = [0u8; 66];
                    temp_preimage[..33].copy_from_slice(&tlc_pub.0);
                    let temp_id: Hash256 = HashAlgorithm::CkbHash.hash(temp_preimage).into();
                    let wallet_lock = crate::chain::SimulatedChain::wallet_lock_script(
                        fnn::fiber::Privkey::from([0xA0 + wallet as u8; 32]),
                    );
                    let raw_payload = serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": 1,
                        "method": "open_channel_with_external_funding",
                        "params": [fiber_json_types::OpenChannelWithExternalFundingParams {
                            pubkey: self.runtime.peers[lsp_node].into(),
                            funding_amount: TENANT_FUNDING_AMOUNT,
                            funding_lock_script: wallet_lock.clone().into(),
                            funding_lock_script_cell_deps: None,
                            funding_udt_type_script: None,
                            shutdown_script: wallet_lock.into(),
                            public: Some(false),
                            commitment_delay_epoch: Some(
                                ckb_types::core::EpochNumberWithFraction::new(1, 0, 1)
                                    .full_value()
                                    .into(),
                            ),
                            commitment_fee_rate: Some(1_000),
                            funding_fee_rate: Some(1_000),
                            tlc_expiry_delta: None,
                            tlc_min_value: None,
                            tlc_fee_proportional_millionths: Some(0),
                            max_tlc_value_in_flight: None,
                            max_tlc_number_in_flight: None,
                            external_channel_signer: Some(
                                fiber_lsp_sdk::json::open_material_to_rpc(&material),
                            ),
                        }]
                    })
                    .to_string();

                    self.coverage.arm("pause:OpenTenantChannelSplitWrite");
                    let mut split_pause =
                        simulation::pause_after_tenant_opening_persisted(tenant_pubkey, temp_id, 0);
                    let (raw_tx, mut raw_rx) = oneshot::channel();
                    self.runtime.wallets.borrow()[wallet]
                        .commands
                        .as_ref()
                        .with_context(|| format!("{} offline", WALLET_HOSTS[wallet]))?
                        .send(WalletCommand::RawRpc {
                            bearer_token: Some(bearer_token),
                            raw_payload,
                            reply: raw_tx,
                        })
                        .map_err(|_| anyhow!("{} closed", WALLET_HOSTS[wallet]))?;
                    let hit = self.until(
                        "random LSP hits OpenTenantChannelSplitWrite dual-write boundary",
                        |_| {
                            if split_pause.reached() {
                                return Ok(Some(true));
                            }
                            match raw_rx.try_recv() {
                                Ok(_) | Err(oneshot::error::TryRecvError::Closed) => {
                                    Ok(Some(false))
                                }
                                Err(oneshot::error::TryRecvError::Empty) => Ok(None),
                            }
                        },
                    )?;
                    if !hit {
                        drop(split_pause);
                        continue;
                    }
                    // Verify torn split-write state before crash: TenantChannelOpening is persisted
                    // while ChannelActorState has not been created yet.
                    {
                        let tenant_store = self
                            .runtime
                            .store(lsp_node)?
                            .namespaced(NodeNamespace::hosted_tenant(tenant_id.as_str()));
                        ensure!(
                            tenant_store.get_tenant_channel_opening(&temp_id).is_some()
                                && tenant_store.get_channel_actor_state(&temp_id).is_none(),
                            "OpenTenantChannelSplitWrite expected persisted TenantChannelOpening without ChannelActorState for {temp_id}"
                        );
                    }
                    self.coverage
                        .record_fired("pause:OpenTenantChannelSplitWrite", 1);
                    self.coverage.hit("lsp_random_protocol_point");
                    self.runtime.crash(lsp_node);
                    drop(split_pause);
                    lsp_crashes += 1;
                    self.restart_lsp_after_protocol_point_crash(
                        lsp_node,
                        tenant_ids,
                        tenant_channels,
                    )?;
                    let _ = self.until(
                        "interrupted open_channel_with_external_funding completes or fails",
                        |_| match raw_rx.try_recv() {
                            Ok(_) | Err(oneshot::error::TryRecvError::Closed) => Ok(Some(())),
                            Err(oneshot::error::TryRecvError::Empty) => Ok(None),
                        },
                    );
                    self.until(
                        "tenant startup recovery cleans up orphaned OpenTenantChannelSplitWrite opening",
                        |s| {
                            let tenant_store = s
                                .runtime
                                .store(lsp_node)?
                                .namespaced(NodeNamespace::hosted_tenant(tenant_id.as_str()));
                            let opening_gone =
                                tenant_store.get_tenant_channel_opening(&temp_id).is_none();
                            let ch_gone =
                                tenant_store.get_channel_actor_state(&temp_id).is_none();
                            Ok((opening_gone && ch_gone).then_some(()))
                        },
                    )?;
                    self.wait_tenant_idle(tenant_id)?;
                    self.runtime.note(format_args!(
                        "lsp-random protocol-point OpenTenantChannelSplitWrite recovered {temp_id} on {}",
                        WALLET_HOSTS[wallet]
                    ));
                }

                _ => {}
            }

            // Ensure both active tenants and their primary channels are healthy before the next point.
            for w in 0..2 {
                self.ensure_wallet_online(w)?;
                let _ = self.lsp_call(|reply| {
                    LspServiceMessage::EnsureTenant(tenant_ids[w].clone(), reply)
                })?;
                self.wait_tenant_channel_online(&tenant_ids[w], tenant_channels[w])?;
            }
            self.assert_all_cold_tenants_channels_offline()?;
        }

        Ok((succeeded, cancelled, lsp_crashes))
    }

    fn restart_lsp_after_protocol_point_crash(
        &mut self,
        lsp_node: usize,
        tenant_ids: &[TenantId],
        tenant_channels: &[Hash256],
    ) -> Result<()> {
        for _ in 0..4 {
            self.step()?;
        }
        self.runtime.restart(lsp_node);
        self.wait_lsp_ready()?;
        self.start_lsp_watchtower()?;
        for w in 0..2 {
            self.ensure_wallet_online(w)?;
            let _ = self
                .lsp_call(|reply| LspServiceMessage::EnsureTenant(tenant_ids[w].clone(), reply))?;
            self.wait_tenant_channel_online(&tenant_ids[w], tenant_channels[w])?;
        }
        Ok(())
    }

    fn verify_single_lsp_delivery(
        &self,
        lsp_node: usize,
        tenant_id: &TenantId,
        payment_hash: Hash256,
    ) -> Result<()> {
        let store = self.runtime.store(lsp_node)?;
        let lsp_store = store.namespaced(NodeNamespace::lsp_metadata());
        let deliveries =
            fnn::lsp::LspPaymentDeliveryStore::list_lsp_payment_deliveries_by_payment_hash(
                &lsp_store,
                &payment_hash,
            )
            .unwrap_or_default();
        let matching = deliveries
            .iter()
            .filter(|d| &d.tenant_id == tenant_id)
            .count();
        ensure!(
            matching == 1,
            "expected exactly 1 LSP delivery for tenant {tenant_id} hash {payment_hash}, found {matching}"
        );
        Ok(())
    }

    pub(super) fn run_random_lsp_offline_force_close_probe(
        &mut self,
        seed: u64,
        state: &RandomLspState,
        public_nodes: usize,
    ) -> Result<bool> {
        let lsp_node = state.lsp_node;
        let Some(towers) = &self.runtime.watchtowers else {
            return Ok(false);
        };
        if towers[lsp_node].mode != crate::tower::TowerMode::BuiltIn {
            return Ok(false);
        }
        self.start_lsp_watchtower()?;
        let tenant_id = &state.tenant_ids[0];
        let channel_id = state.tenant_channels[0];
        self.ensure_wallet_online(0)?;
        self.wait_tenant_idle(tenant_id)?;
        self.wait_tenant_channel_online(tenant_id, channel_id)?;

        let mut rng = StdRng::seed_from_u64(seed ^ 0x6c73_7077_6174_6368);
        let mut candidates: Vec<usize> = (0..public_nodes).filter(|&n| n != lsp_node).collect();
        candidates.shuffle(&mut rng);

        // Commit up to 2 simultaneous hold TLCs (>= 61 CKB each) on SDK-0's hosted channel before
        // force-closing offline so watchtower settlement executes multi-round ExternalFundingRequired!
        // Commit sequentially while rotating candidates and watching for PaymentStatus::Failed so
        // an intermediate-hop liquidity exhaustion tries another payer instead of timing out.
        let mut held_tlcs: Vec<(usize, u128, Hash256, Hash256)> = Vec::new();
        let mut next_candidate_offset = 0usize;
        for _ in 0..2 {
            if candidates.is_empty() {
                break;
            }
            let mut rotated = Vec::with_capacity(candidates.len());
            for i in 0..candidates.len() {
                rotated.push(candidates[(next_candidate_offset + i) % candidates.len()]);
            }
            let mut committed = false;
            'amount_loop: for amount in [500 * 100_000_000u128, 200 * 100_000_000u128] {
                let mut untried = rotated.clone();
                while !untried.is_empty() {
                    let mut pre_bytes = [0u8; 32];
                    rng.fill(&mut pre_bytes);
                    let preimage = Hash256::from(pre_bytes);
                    let payment_hash: Hash256 = HashAlgorithm::CkbHash.hash(preimage).into();
                    let inv: InvoiceResult =
                        self.wallet_call(0, |reply| WalletCommand::CreateHoldInvoice {
                            amount,
                            payment_hash,
                            preimage,
                            reply,
                        })?;
                    let Some(payer) = self.pick_public_payer(&untried, &inv.invoice_address)?
                    else {
                        break;
                    };
                    untried.retain(|&p| p != payer);
                    let sent = self.pay(
                        payer,
                        SendPaymentCommand {
                            invoice: Some(inv.invoice_address),
                            ..Default::default()
                        },
                    )?;
                    ensure!(sent == payment_hash);
                    let received = self.until(
                        "random LSP force-close hold TLC committed on hosted channel",
                        |s| {
                            if s.wallet_invoice_status_from_store(tenant_id, payment_hash)
                                .unwrap_or(None)
                                == Some(CkbInvoiceStatus::Received)
                            {
                                return Ok(Some(true));
                            }
                            if s.runtime.payment_status(payer, payment_hash)
                                == Some(PaymentStatus::Failed)
                            {
                                return Ok(Some(false));
                            }
                            Ok(None)
                        },
                    )?;
                    if received {
                        held_tlcs.push((payer, amount, preimage, payment_hash));
                        if let Some(pos) = candidates.iter().position(|&p| p == payer) {
                            next_candidate_offset = (pos + 1) % candidates.len();
                        }
                        committed = true;
                        break 'amount_loop;
                    }
                }
            }
            if !committed {
                break;
            }
        }
        if held_tlcs.is_empty() {
            return Ok(false);
        }

        // Crash SDK-0 so it is offline while LSP force-closes the hosted private channel.
        self.runtime.crash_wallet(0);
        let shutdown_reply = self.runtime.request(lsp_node, |reply| {
            FiberActorCommand::ControlFiberChannel(fnn::fiber::channel::ChannelCommandWithId {
                channel_id,
                command: fnn::fiber::channel::ChannelCommand::Shutdown(
                    fnn::fiber::channel::ShutdownCommand {
                        close_script: None,
                        fee_rate: None,
                        force: true,
                    },
                    reply,
                ),
            })
        })?;
        self.reply("random LSP force close hosted channel", shutdown_reply)?;
        let commitment = self.until("random LSP force close confirmed on chain", |s| {
            Ok(s.runtime.channel(lsp_node, &channel_id).and_then(|st| {
                matches!(st.state, ChannelState::Closed(flags) if flags.contains(CloseFlags::UNCOOPERATIVE_LOCAL))
                    .then(|| st.shutdown_transaction_hash.clone().map(Hash256::from))
                    .flatten()
            }))
        })?;
        self.runtime.note(format_args!(
            "lsp-random force-closed hosted channel {channel_id} commitment={commitment} while SDK-0 offline tlcs={}",
            held_tlcs.len()
        ));

        // Advance past commitment delay while keeping TLCs unexpired.
        self.advance_clock_past(self.clock_ms());

        // SDK-0 returns online and registers preimages with tenant watchtower.
        // On half the seeds, pause signing across WATCHTOWER_HOLD_TTL_MS (30 min) so the tenant
        // watchtower creates an ExternalFundingRequired request, expires it past TTL, and enters
        // WatchtowerSigningStatus::Backoff before SDK-0 observes Backoff and recovers!
        let exercise_backoff = domain_rng(seed, b"wtbackof").random_ratio(1, 2);
        let mut wt_adv_rng = StdRng::seed_from_u64(seed ^ 0x7774_6164_7674_616d);
        let wt_tamper = match wt_adv_rng.random_range(0..4) {
            0 => LspTamperKind::WatchtowerFeeDrain {
                extra_fee: 10_000_000,
            },
            1 => LspTamperKind::WatchtowerWrongSince {
                since: 0x4000_0000_0000_0001,
            },
            2 => LspTamperKind::WatchtowerWrongDestination,
            _ => LspTamperKind::WatchtowerExtraInput,
        };
        let wt_rejections_before =
            self.runtime.wallets.borrow()[0].sdk_watchtower_rejections_verified;
        self.runtime.restart_wallet(0);
        self.wait_wallet_online(0)?;
        if exercise_backoff {
            self.runtime.wallets.borrow()[0].signing_paused.set(true);
        } else {
            self.runtime.wallets.borrow()[0]
                .sdk_policy
                .borrow_mut()
                .lsp_tamper = Some(wt_tamper);
        }
        for &(_, _, preimage, payment_hash) in &held_tlcs {
            self.wallet_call(0, |reply| WalletCommand::CreateWatchPreimage {
                payment_hash,
                preimage,
                reply,
            })?;
        }
        if exercise_backoff {
            // Scan 1 creates the unsigned ExternalFundingRequired request while SDK-0 is paused;
            // Scan 2 after WATCHTOWER_HOLD_TTL_MS expires it and arms Backoff!
            self.scan_onchain([lsp_node])?;
            for _ in 0..6 {
                self.step()?;
            }
            self.advance_clock_past(
                self.clock_ms()
                    .saturating_add(WATCHTOWER_HOLD_TTL_MS + 5_000),
            );
            self.scan_onchain([lsp_node])?;
            for _ in 0..6 {
                self.step()?;
            }
            self.runtime.wallets.borrow()[0].signing_paused.set(false);
            self.until(
                "SDK-0 observes WatchtowerSigningStatus::Backoff after TTL expiry",
                |s| Ok((s.runtime.wallets.borrow()[0].watchtower_backoff_hits >= 1).then_some(())),
            )?;
            self.runtime.note(format_args!(
                "lsp-random SDK-0 observed Watchtower Backoff hits={}",
                self.runtime.wallets.borrow()[0].watchtower_backoff_hits
            ));
            // Advance past 5-minute initial backoff so fresh ExternalFundingRequired requests resume.
            self.advance_clock_past(self.clock_ms().saturating_add(6 * 60 * 1000));
            self.runtime.wallets.borrow()[0]
                .sdk_policy
                .borrow_mut()
                .lsp_tamper = Some(wt_tamper);
        }
        let prev_dups = self.wallet_rpc(0).duplicates_sent();
        self.wallet_rpc(0)
            .set_fault(Some(LspRpcFault::DuplicateRequest {
                method: Some("submit_watchtower_signature"),
                copies: 2,
                once: true,
            }));
        let tenant_ctx = self
            .lsp_call(|reply| LspServiceMessage::GetTenantRpcContext(tenant_id.clone(), reply))?;
        let access = self.tower(lsp_node)?.access.clone();
        let first_hit = self.runtime.tower_hits[lsp_node].len();
        let timeout = ChainFault::Timeout(Duration::from_millis(20));
        access.set_for(ChainEndpoint::Watchtower, "send_transaction", timeout);
        self.coverage.arm("lsp_watchtower_send_timeout");
        let timeout_result = self.until(
            "hosted watchtower submission times out without spending",
            |s| {
                ensure!(
                    s.runtime.chain.commitment_spend(commitment).is_none(),
                    "hosted commitment {commitment} spent before the watchtower timeout"
                );
                if s.runtime.tower_hits[lsp_node][first_hit..]
                    .iter()
                    .any(|hit| {
                        hit.endpoint == ChainEndpoint::Watchtower
                            && hit.request == "send_transaction"
                            && hit.fault == timeout
                    })
                {
                    return Ok(Some(()));
                }
                if s.runtime.elapsed().as_millis().is_multiple_of(50) {
                    s.scan_onchain([lsp_node])?;
                    tenant_ctx.check_channels_shutdown();
                }
                Ok(None)
            },
        );
        access.set(ChainFault::Healthy);
        timeout_result?;
        self.coverage.record_fired("lsp_watchtower_send_timeout", 1);
        self.runtime
            .note("lsp-random cleared Watchtower send_transaction Timeout after hit");

        // On half the seeds, also inject a definitive `-1111` RBF rejection on the
        // externally-funded settlement tx to exercise `handle_external_settlement_send_error_on_chain`,
        // `evict_failed_signed_settlement_tx`, `WatchtowerSigningStatus::Backoff`, and SDK re-signing.
        let armed_rbf = !seed.is_multiple_of(4);
        if armed_rbf {
            self.runtime.chain.arm_rbf_storm(1);
            self.coverage.arm("lsp_watchtower_definitive_rbf_recovered");
        }

        self.until(
            "random SDK-0 self-funds and settles multi-TLC hosted commitment on-chain via watchtower",
            |s| {
                if s.runtime.elapsed().as_millis().is_multiple_of(50) {
                    // Advance past external-signer retry backoff (~1-5s) when RBF rejection fired.
                    if armed_rbf && !s.runtime.chain.commitment_settled(commitment) {
                        s.advance_clock_past(s.clock_ms() + 6_000);
                    }
                    s.scan_onchain([lsp_node])?;
                    tenant_ctx.check_channels_shutdown();
                }
                let settled = s.runtime.chain.commitment_settled(commitment);
                let all_payers_ok = held_tlcs.iter().all(|&(payer, _, _, hash)| {
                    s.runtime.payment_status(payer, hash) == Some(PaymentStatus::Success)
                });
                let signed = s.runtime.wallets.borrow()[0].watchtower_sigs_applied
                    >= held_tlcs.len() as u64;
                let lsp_closed = s
                    .runtime
                    .channel(lsp_node, &channel_id)
                    .is_some_and(|st| st.is_closed() && !st.is_waiting_onchain_settlement());
                let tenant_closed = s
                    .tenant_channel_state(tenant_id, channel_id)?
                    .is_some_and(|st| st.is_closed() && !st.is_waiting_onchain_settlement());
                Ok((settled && all_payers_ok && signed && lsp_closed && tenant_closed).then_some(()))
            },
        )?;
        if armed_rbf {
            self.coverage.hit("lsp_watchtower_definitive_rbf_recovered");
            self.coverage
                .record_fired("lsp_watchtower_definitive_rbf_recovered", 1);
        }
        drop(tenant_ctx);
        self.clear_sdk_policies();
        let wt_rejections_delta = self.runtime.wallets.borrow()[0]
            .sdk_watchtower_rejections_verified
            .saturating_sub(wt_rejections_before);
        self.coverage
            .add("lsp_watchtower_tamper_rejected", wt_rejections_delta);
        ensure!(
            self.wallet_rpc(0).duplicates_sent() > prev_dups,
            "duplicate submit_watchtower_signature did not fire in random LSP probe"
        );
        self.wait_payment_actor(lsp_node)?;
        // After force-close finalization with all TLCs settled on-chain, the tenant must be
        // idle and evictable (PR #1798: count_active_hosted_tlcs skips finalized force-close).
        let post_fc_evict =
            self.lsp_call_raw(|reply| LspServiceMessage::EvictTenant(tenant_id.clone(), reply))?;
        ensure!(
            post_fc_evict.is_ok(),
            "EvictTenant failed after finalized force-close for {tenant_id}: {post_fc_evict:?}"
        );
        self.coverage.hit("lsp_finalized_force_close_evicted");
        let wt_settlements = simulation::take_tlc_settlements();
        crate::oracle::HostedChannelConservationOracle::audit(
            &self.runtime,
            &wt_settlements,
            &self.coverage,
        )?;
        self.runtime.note(format_args!(
            "lsp-random self-funded watchtower settled commitment={commitment} tlcs={} backoff={} watchtower_sigs={}",
            held_tlcs.len(),
            exercise_backoff,
            self.runtime.wallets.borrow()[0].watchtower_sigs_applied
        ));
        Ok(true)
    }

    /// Random-swarm probe (~33% of all random swarm seeds, 2/3 of `TowerMode::BuiltIn` seeds)
    /// exercising uncooperative force-close of an active hosted-tenant channel while the external
    /// SDK signer is disrupted (crashed mid-signing or slow-signing an in-flight payment),
    /// followed by SDK recovery and watchtower on-chain settlement.
    ///
    /// Gated on `TowerMode::BuiltIn` (matching `run_random_lsp_offline_force_close_probe`) because
    /// hosted-tenant `ExternalFundingRequired` watchtower settlement runs on the LSP node's
    /// built-in watchtower store rather than an external/shared watchtower server.
    fn run_random_external_signer_force_close_probe(
        &mut self,
        seed: u64,
        state: &RandomLspState,
    ) -> Result<()> {
        let lsp_node = state.lsp_node;
        let Some(towers) = &self.runtime.watchtowers else {
            return Ok(());
        };
        if towers[lsp_node].mode != crate::tower::TowerMode::BuiltIn {
            return Ok(());
        }
        let mut rng = domain_rng(seed, b"extsgfc1");

        // Use SDK-0 so SDK-1/SDK-2 (which execute `WalletCommand::SettleInvoice` later in
        // `run_random_lsp_tenant_isolation_and_notify_probe`) never iterate over a closed channel.
        let wallet = 0usize;
        let tenant_id = state.tenant_ids[wallet].clone();
        let primary_channel = state.tenant_channels[wallet];

        for w in 0..2 {
            self.ensure_wallet_online(w)?;
            let _ = self.lsp_call(|reply| {
                LspServiceMessage::EnsureTenant(state.tenant_ids[w].clone(), reply)
            })?;
            self.wait_tenant_idle(&state.tenant_ids[w])?;
            self.wait_tenant_channel_online(&state.tenant_ids[w], state.tenant_channels[w])?;
        }

        // Open a dedicated hosted channel on SDK-wallet sized strictly above `primary_channel`'s
        // local balance so direct `SDK-wallet -> LSP` payments above `primary_balance` route
        // deterministically over `probe_channel` while primary channels remain untouched for
        // subsequent probes.
        let primary_balance = self
            .tenant_channel_state(&tenant_id, primary_channel)?
            .context("missing primary hosted channel state")?
            .get_local_balance();
        let warmup_amount = primary_balance.saturating_add(1_000 * 100_000_000);
        let disrupted_amount = primary_balance.saturating_add(500 * 100_000_000);
        let probe_funding = primary_balance
            .saturating_mul(2)
            .saturating_add(4_000 * 100_000_000);

        let probe_channel = self.wallet_call(wallet, |reply| WalletCommand::OpenChannel {
            funding_amount: probe_funding,
            reply,
        })?;
        self.wait_tenant_channel_online(&tenant_id, probe_channel)?;

        // Warm up `probe_channel` with one settled direct payment (`SDK-wallet -> LSP`) so both
        // LSP and hosted tenant hold non-zero balances on `probe_channel` (ensuring LSP watchtower
        // sweeps `to_local` across BuiltIn, per-node External, and shared External watchtower modes).
        let lsp_key = fnn::fiber::Privkey::from([(lsp_node + 1) as u8; 32]);
        let mut warmup_pre_bytes = [0u8; 32];
        rng.fill(&mut warmup_pre_bytes);
        let warmup_preimage = Hash256::from(warmup_pre_bytes);
        let warmup_hash: Hash256 = HashAlgorithm::CkbHash.hash(warmup_preimage).into();
        let warmup_invoice = InvoiceBuilder::new(Currency::Fibd)
            .amount(Some(warmup_amount))
            .payment_hash(warmup_hash)
            .payee_pub_key(self.runtime.peers[lsp_node].into())
            .build_with_sign(|msg| secp256k1::SECP256K1.sign_ecdsa_recoverable(msg, &lsp_key.0))?;
        let warmup_invoice_str = warmup_invoice.to_string();
        let mut warmup_add_reply = self.runtime.request(lsp_node, |reply| {
            FiberActorCommand::AddInvoice(warmup_invoice, Some(warmup_preimage), reply)
        })?;
        self.until("ext-signer force-close warmup LSP invoice recorded", |_| {
            receive(&mut warmup_add_reply)?
                .transpose()
                .map_err(Into::into)
        })?;
        let _: GetPaymentCommandResult =
            self.wallet_call(wallet, |reply| WalletCommand::SendPayment {
                channel_id: probe_channel,
                invoice: warmup_invoice_str,
                amount: warmup_amount,
                payment_hash: warmup_hash,
                use_trampoline: false,
                reply,
            })?;
        self.until("ext-signer force-close warmup payment succeeded", |s| {
            let paid = s.runtime.nodes.borrow()[lsp_node]
                .node
                .as_ref()
                .and_then(|node| node.store.get_invoice_status(&warmup_hash))
                == Some(CkbInvoiceStatus::Paid);
            let payer_ok = s.wallet_payment_status_from_store(&tenant_id, warmup_hash)
                == Some(PaymentStatus::Success);
            Ok((paid && payer_ok).then_some(()))
        })?;
        self.wait_tenant_idle(&tenant_id)?;
        let lsp_probe_balance = self
            .runtime
            .channel(lsp_node, &probe_channel)
            .map(|st| st.get_local_balance())
            .unwrap_or(0);
        ensure!(
            lsp_probe_balance >= warmup_amount,
            "warmup payment did not route over probe_channel {probe_channel} (lsp local balance={lsp_probe_balance})"
        );

        // Initiate an in-flight hold payment (`SDK-wallet -> LSP`) on `probe_channel` while
        // disrupting the external signer (either crashing SDK-wallet mid-signing or injecting
        // SlowSigner + RPC signing delay), then force-close `probe_channel` from LSP while
        // signing is disrupted.
        let mut pre_bytes = [0u8; 32];
        rng.fill(&mut pre_bytes);
        let preimage = Hash256::from(pre_bytes);
        let payment_hash: Hash256 = HashAlgorithm::CkbHash.hash(preimage).into();
        let hold_invoice = InvoiceBuilder::new(Currency::Fibd)
            .amount(Some(disrupted_amount))
            .payment_hash(payment_hash)
            .payee_pub_key(self.runtime.peers[lsp_node].into())
            .build_with_sign(|msg| secp256k1::SECP256K1.sign_ecdsa_recoverable(msg, &lsp_key.0))?;
        let hold_invoice_str = hold_invoice.to_string();
        let mut hold_add_reply = self.runtime.request(lsp_node, |reply| {
            FiberActorCommand::AddInvoice(hold_invoice, None, reply)
        })?;
        self.until("ext-signer force-close hold LSP invoice recorded", |_| {
            receive(&mut hold_add_reply)?
                .transpose()
                .map_err(Into::into)
        })?;

        let crash_mid_signing = rng.random_bool(0.5);
        if crash_mid_signing {
            self.runtime.wallets.borrow()[wallet]
                .signing_paused
                .set(true);
        } else {
            {
                let wallets = self.runtime.wallets.borrow();
                let mut policy = wallets[wallet].sdk_policy.borrow_mut();
                policy.poll_delay = Duration::from_millis(80);
                policy.sign_delay = Duration::from_millis(120);
            }
            self.wallet_rpc(wallet)
                .set_fault(Some(LspRpcFault::DelayRequest {
                    method: Some("submit_channel_signature"),
                    duration: Duration::from_millis(120),
                    once: true,
                }));
        }

        let _: GetPaymentCommandResult =
            self.wallet_call(wallet, |reply| WalletCommand::SendPayment {
                channel_id: probe_channel,
                invoice: hold_invoice_str,
                amount: disrupted_amount,
                payment_hash,
                use_trampoline: false,
                reply,
            })?;

        self.until(
            "ext-signer force-close probe reaches awaiting external signature on probe_channel",
            |s| {
                if s.tenant_channel_awaiting_signature(&tenant_id, probe_channel) {
                    return Ok(Some(()));
                }
                if s.wallet_payment_status_from_store(&tenant_id, payment_hash)
                    == Some(PaymentStatus::Failed)
                {
                    return Ok(Some(()));
                }
                Ok(None)
            },
        )?;

        if crash_mid_signing {
            self.runtime.crash_wallet(wallet);
            for _ in 0..3 {
                self.step()?;
            }
        }

        // Trigger uncooperative force-close from LSP while external signing is disrupted.
        let shutdown_reply = self.runtime.request(lsp_node, |reply| {
            FiberActorCommand::ControlFiberChannel(fnn::fiber::channel::ChannelCommandWithId {
                channel_id: probe_channel,
                command: fnn::fiber::channel::ChannelCommand::Shutdown(
                    fnn::fiber::channel::ShutdownCommand {
                        close_script: None,
                        fee_rate: None,
                        force: true,
                    },
                    reply,
                ),
            })
        })?;
        self.reply(
            "ext-signer force-close shutdown hosted channel",
            shutdown_reply,
        )?;

        let commitment = self.until("ext-signer force-close commitment confirmed on chain", |s| {
            Ok(s.runtime.channel(lsp_node, &probe_channel).and_then(|st| {
                matches!(st.state, ChannelState::Closed(flags) if flags.contains(CloseFlags::UNCOOPERATIVE_LOCAL))
                    .then(|| st.shutdown_transaction_hash.clone().map(Hash256::from))
                    .flatten()
            }))
        })?;

        // Recover SDK-wallet and clear slow-signer / RPC faults.
        self.clear_sdk_policies();
        self.wallet_rpc(wallet).set_fault(None);
        if !self.runtime.wallets.borrow()[wallet].online {
            self.runtime.restart_wallet(wallet);
            self.wait_wallet_online(wallet)?;
        }
        self.runtime.wallets.borrow()[wallet]
            .signing_paused
            .set(false);

        // Start LSP watchtower (works in BuiltIn, per-node External, and shared External modes)
        // and advance clock past commitment delay (plus any committed TLC expiry).
        self.start_lsp_watchtower()?;
        let max_tlc_expiry = self
            .runtime
            .channel(lsp_node, &probe_channel)
            .and_then(|st| {
                st.tlc_state
                    .offered_tlcs
                    .tlcs
                    .iter()
                    .chain(st.tlc_state.received_tlcs.tlcs.iter())
                    .map(|tlc| tlc.expiry)
                    .max()
            });
        match max_tlc_expiry {
            Some(expiry) => self.advance_clock_past(expiry.saturating_add(10_000)),
            None => self.advance_clock_past(self.clock_ms()),
        }

        let tenant_ctx = self
            .lsp_call(|reply| LspServiceMessage::GetTenantRpcContext(tenant_id.clone(), reply))?;
        let settle_res = self.until(
            "ext-signer force-close settled on-chain on both LSP and hosted tenant",
            |s| {
                if s.runtime.elapsed().as_millis().is_multiple_of(50) {
                    s.scan_onchain([lsp_node])?;
                    tenant_ctx.check_channels_shutdown();
                }
                let settled = s.runtime.chain.commitment_settled(commitment);
                let lsp_closed = s
                    .runtime
                    .channel(lsp_node, &probe_channel)
                    .is_some_and(|st| st.is_closed() && !st.is_waiting_onchain_settlement());
                let tenant_closed = s
                    .tenant_channel_state(&tenant_id, probe_channel)?
                    .is_some_and(|st| {
                        st.is_closed()
                            && !st.is_waiting_onchain_settlement()
                            && !st.signing_context.is_awaiting_signature()
                    });
                Ok((settled && lsp_closed && tenant_closed).then_some(()))
            },
        );
        drop(tenant_ctx);
        if let Err(err) = settle_res {
            let settled = self.runtime.chain.commitment_settled(commitment);
            let lsp_st = self
                .runtime
                .channel(lsp_node, &probe_channel)
                .map(|st| (st.state, st.is_waiting_onchain_settlement()));
            let tenant_st = self
                .tenant_channel_state(&tenant_id, probe_channel)?
                .map(|st| {
                    (
                        st.state,
                        st.is_waiting_onchain_settlement(),
                        st.signing_context.is_awaiting_signature(),
                    )
                });
            return Err(err.context(format!(
                "ext-signer force-close settlement diagnostics: channel={probe_channel} commitment={commitment} settled={settled} lsp={lsp_st:?} tenant={tenant_st:?} shared_wt={} crash_mid_signing={crash_mid_signing}",
                self.is_shared_external_watchtower()
            )));
        }

        // Verify the disrupted payment reached a clean terminal state (never stuck Inflight).
        let final_payment_status =
            self.until(
                "ext-signer force-close disrupted payment reaches terminal state",
                |s| {
                    let status = s.wallet_payment_status_from_store(&tenant_id, payment_hash);
                    Ok(status
                        .filter(|st| matches!(st, PaymentStatus::Failed | PaymentStatus::Success)))
                },
            )?;
        ensure!(
            final_payment_status == PaymentStatus::Failed,
            "expected disrupted unsettled payment {payment_hash} to fail cleanly, got {final_payment_status:?}"
        );

        // Ensure both tenants are idle and their primary channels remain healthy.
        for w in 0..2 {
            self.wait_tenant_idle(&state.tenant_ids[w])?;
            self.wait_tenant_channel_online(&state.tenant_ids[w], state.tenant_channels[w])?;
        }
        self.assert_all_cold_tenants_channels_offline()?;

        self.coverage.hit("lsp_random_external_signer_force_close");
        self.runtime.note(format_args!(
            "lsp-random external-signer force-close settled wallet={} channel={probe_channel} commitment={commitment} crash_mid_signing={crash_mid_signing} shared_wt={}",
            WALLET_HOSTS[wallet],
            self.is_shared_external_watchtower(),
        ));
        Ok(())
    }

    /// Force-close a dedicated hosted SimpleUDT channel during external signing.
    fn run_random_hosted_udt_force_close_probe(
        &mut self,
        seed: u64,
        state: &RandomLspState,
    ) -> Result<()> {
        use fnn::fiber::channel::{ChannelCommand, ChannelCommandWithId, ShutdownCommand};
        use fnn::fiber::config::MILLI_SECONDS_PER_EPOCH;

        let lsp_node = state.lsp_node;
        let mut rng = domain_rng(seed, b"lspudtfc");
        let Some(towers) = &self.runtime.watchtowers else {
            return Ok(());
        };
        if towers[lsp_node].mode != crate::tower::TowerMode::BuiltIn {
            return Ok(());
        }

        const WALLET: usize = 0;
        const FUNDING: u128 = 100_000;
        const WARMUP: u128 = 25_000;
        const HELD: u128 = 12_500;

        let tenant_id = &state.tenant_ids[WALLET];
        self.ensure_wallet_online(WALLET)?;
        let _ = self.lsp_call(|reply| LspServiceMessage::EnsureTenant(tenant_id.clone(), reply))?;
        self.wait_tenant_idle(tenant_id)?;
        self.wait_tenant_channel_online(tenant_id, state.tenant_channels[WALLET])?;
        let udt_script = get_script_by_contract(Contract::SimpleUDT, &[0x3d; 32]);

        // The LSP host auto-accepts hosted tenant channel offers with `FUNDING_AMOUNT`.
        let channel = self.wallet_call(WALLET, |reply| WalletCommand::OpenUdtChannel {
            funding_amount: FUNDING,
            udt_script: udt_script.clone(),
            reply,
        })?;
        self.wait_tenant_channel_online(tenant_id, channel)?;

        let tenant = self
            .tenant_channel_state(tenant_id, channel)?
            .context("missing hosted SimpleUDT channel")?;
        let lsp = self
            .runtime
            .channel(lsp_node, &channel)
            .context("missing LSP SimpleUDT channel")?;
        let lsp_funding = lsp.get_local_balance();
        ensure!(
            tenant.funding_udt_type_script.as_ref() == Some(&udt_script)
                && lsp.funding_udt_type_script.as_ref() == Some(&udt_script)
                && tenant.get_local_balance() == FUNDING
                && lsp_funding == FUNDING_AMOUNT,
            "unexpected hosted SimpleUDT funding on {channel}: tenant={} lsp={lsp_funding}",
            tenant.get_local_balance()
        );
        let funding = lsp
            .get_funding_transaction_outpoint()
            .context("missing SimpleUDT funding outpoint")?;
        let (funding_cell, funding_data) = self
            .runtime
            .chain
            .live_cell(&funding)
            .context("hosted SimpleUDT funding output is not live")?;
        ensure!(
            funding_cell.type_().to_opt().as_ref() == Some(&udt_script)
                && funding_data == (FUNDING + lsp_funding).to_le_bytes(),
            "incorrect on-chain funding for hosted SimpleUDT channel {channel}"
        );
        let lsp_key = fnn::fiber::Privkey::from([(lsp_node + 1) as u8; 32]);
        let tenant_lock = tenant.get_local_shutdown_script();
        let lsp_lock = crate::chain::SimulatedChain::wallet_lock_script(lsp_key.clone());
        let balances = |s: &Self| {
            [&tenant_lock, &lsp_lock]
                .map(|lock| s.runtime.chain.lock_udt_balance(lock, &udt_script))
        };
        let [tenant_before, lsp_before] = balances(self);

        let mut invoice = |s: &mut Self, amount, settle: bool| -> Result<_> {
            let preimage = Hash256::from(rng.random::<[u8; 32]>());
            let payment_hash = HashAlgorithm::CkbHash.hash(preimage).into();
            let invoice = InvoiceBuilder::new(Currency::Fibd)
                .amount(Some(amount))
                .payment_hash(payment_hash)
                .udt_type_script(udt_script.clone())
                .payee_pub_key(s.runtime.peers[lsp_node].into())
                .build_with_sign(|msg| {
                    secp256k1::SECP256K1.sign_ecdsa_recoverable(msg, &lsp_key.0)
                })?;
            let invoice_str = invoice.to_string();
            let mut reply = s.runtime.request(lsp_node, |reply| {
                FiberActorCommand::AddInvoice(invoice, settle.then_some(preimage), reply)
            })?;
            s.until("LSP records hosted SimpleUDT invoice", |_| {
                receive(&mut reply)?.transpose().map_err(Into::into)
            })?;
            Ok((payment_hash, invoice_str))
        };
        let send_payment = |s: &mut Self, (payment_hash, invoice), amount| -> Result<()> {
            s.wallet_call(WALLET, |reply| WalletCommand::SendPayment {
                channel_id: channel,
                invoice,
                amount,
                payment_hash,
                use_trampoline: false,
                reply,
            })?;
            Ok(())
        };

        let (warmup_hash, warmup_invoice) = invoice(self, WARMUP, true)?;
        send_payment(self, (warmup_hash, warmup_invoice), WARMUP)?;
        self.until("hosted SimpleUDT warm-up payment succeeds", |s| {
            let paid = s.runtime.store(lsp_node)?.get_invoice_status(&warmup_hash)
                == Some(CkbInvoiceStatus::Paid);
            let succeeded = s.wallet_payment_status_from_store(tenant_id, warmup_hash)
                == Some(PaymentStatus::Success);
            Ok((paid && succeeded).then_some(()))
        })?;
        self.wait_tenant_idle(tenant_id)?;
        ensure!(
            self.runtime.channel(lsp_node, &channel).is_some_and(|st| {
                st.get_local_balance() == lsp_funding + WARMUP
                    && st.get_remote_balance() == FUNDING - WARMUP
            }),
            "warm-up payment did not settle on hosted SimpleUDT channel {channel}"
        );

        let (held_hash, held_invoice) = invoice(self, HELD, false)?;
        self.runtime.wallets.borrow()[WALLET]
            .signing_paused
            .set(true);
        send_payment(self, (held_hash, held_invoice), HELD)?;
        let expiry = self.until("held SimpleUDT TLC awaits SDK-0 signature", |s| {
            let status = s.wallet_payment_status_from_store(tenant_id, held_hash);
            ensure!(
                !matches!(status, Some(PaymentStatus::Failed | PaymentStatus::Success)),
                "held SimpleUDT payment {held_hash} terminated before signer disruption: {status:?}"
            );
            Ok(s.tenant_channel_state(tenant_id, channel)?
                .filter(|st| st.signing_context.is_awaiting_signature())
                .and_then(|st| {
                    st.tlc_state
                        .offered_tlcs
                        .tlcs
                        .iter()
                        .find(|tlc| tlc.payment_hash == held_hash)
                        .map(|tlc| tlc.expiry)
                }))
        })?;
        self.runtime.crash_wallet(WALLET);
        self.step()?;

        let shutdown = self.runtime.request(lsp_node, |reply| {
            FiberActorCommand::ControlFiberChannel(ChannelCommandWithId {
                channel_id: channel,
                command: ChannelCommand::Shutdown(
                    ShutdownCommand {
                        close_script: None,
                        fee_rate: None,
                        force: true,
                    },
                    reply,
                ),
            })
        })?;
        self.reply("LSP force-closes hosted SimpleUDT channel", shutdown)?;
        let commitment = self.until("hosted SimpleUDT commitment confirmed", |s| {
            Ok(s.runtime
                .channel(lsp_node, &channel)
                .filter(|st| {
                    matches!(st.state, ChannelState::Closed(flags)
                    if flags.contains(CloseFlags::UNCOOPERATIVE_LOCAL))
                })
                .and_then(|st| st.shutdown_transaction_hash.clone())
                .map(Hash256::from))
        })?;
        ensure!(
            self.runtime.chain.confirmed_spend(&funding) == Some(commitment),
            "hosted SimpleUDT commitment {commitment} did not spend funding output {funding}"
        );
        self.runtime.wallets.borrow()[WALLET]
            .signing_paused
            .set(false);
        self.ensure_wallet_online(WALLET)?;
        self.start_lsp_watchtower()?;
        let maturity = self.clock_ms().saturating_add(MILLI_SECONDS_PER_EPOCH);
        self.advance_clock_past(expiry.max(maturity).saturating_add(10_000));

        let tenant_ctx = self
            .lsp_call(|reply| LspServiceMessage::GetTenantRpcContext(tenant_id.clone(), reply))?;
        let finalized = |st: &fnn::fiber::channel::ChannelActorState| {
            st.is_closed()
                && !st.is_waiting_onchain_settlement()
                && !st.signing_context.is_awaiting_signature()
        };
        self.until("watchtower settles hosted SimpleUDT commitment on both sides", |s| {
            if s.runtime.elapsed().as_millis().is_multiple_of(50) {
                s.scan_onchain([lsp_node])?;
                tenant_ctx.check_channels_shutdown();
            }
            let settled = s.runtime.chain.commitment_settled(commitment)
                && s.runtime.channel(lsp_node, &channel).as_deref().is_some_and(finalized)
                && s.tenant_channel_state(tenant_id, channel)?.as_ref().is_some_and(finalized);
            Ok(settled.then_some(()))
        }).with_context(|| format!("hosted SimpleUDT close channel={channel} commitment={commitment} payment={held_hash}"))?;
        drop(tenant_ctx);

        let status = self.until("held SimpleUDT payment reaches terminal status", |s| {
            Ok(s.wallet_payment_status_from_store(tenant_id, held_hash)
                .filter(|status| matches!(status, PaymentStatus::Failed | PaymentStatus::Success)))
        })?;
        ensure!(
            status == PaymentStatus::Failed,
            "held SimpleUDT payment {held_hash} finished as {status:?}"
        );
        self.wait_tenant_idle(tenant_id)?;

        let [tenant_after, lsp_after] = balances(self);
        let tenant_payout = tenant_after.checked_sub(tenant_before);
        let lsp_payout = lsp_after.checked_sub(lsp_before);
        if tenant_payout != Some(FUNDING - WARMUP) || lsp_payout != Some(lsp_funding + WARMUP) {
            self.coverage
                .record_never_violation("never:balance_conservation_violation");
            anyhow::bail!("hosted SimpleUDT payout mismatch on {channel}: SDK-0={tenant_payout:?} LSP={lsp_payout:?}");
        }

        use crate::oracle::{ConsistencyOracle, Endpoint};

        let payer = Endpoint::Tenant(tenant_id.clone());
        let payee = Endpoint::Public(lsp_node);
        ConsistencyOracle::audit(
            &self.runtime,
            &[
                (payer.clone(), payee.clone(), warmup_hash),
                (payer.clone(), payee.clone(), held_hash),
            ],
            &[(payer, payee, channel)],
        )?;

        self.coverage.hit("lsp_random_hosted_udt_force_close");
        self.runtime.note(format_args!(
            "lsp-random hosted SimpleUDT settled channel={channel} commitment={commitment} payment={held_hash} status={status:?} payouts=[{},{}]",
            FUNDING - WARMUP,
            lsp_funding + WARMUP,
        ));
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn run_tenant_to_tenant_payment(
        &mut self,
        seq: usize,
        from_wallet: usize,
        to_wallet: usize,
        tenant_ids: &[TenantId],
        tenant_channels: &[Hash256],
        amount: u128,
        payment_hash: Hash256,
        preimage: Hash256,
        invoice_address: &str,
        use_trampoline: bool,
        chaos: bool,
        rng: &mut StdRng,
    ) -> Result<()> {
        for w in [from_wallet, to_wallet] {
            self.ensure_wallet_online(w)?;
            let _ = self
                .lsp_call(|reply| LspServiceMessage::EnsureTenant(tenant_ids[w].clone(), reply))?;
        }
        self.wait_tenant_channel_online(&tenant_ids[from_wallet], tenant_channels[from_wallet])?;
        self.wait_tenant_channel_online(&tenant_ids[to_wallet], tenant_channels[to_wallet])?;
        if chaos && rng.random_ratio(1, 2) {
            self.wallet_rpc(to_wallet)
                .set_fault(Some(LspRpcFault::DelayRequest {
                    method: Some("submit_channel_signature"),
                    duration: Duration::from_millis(60),
                    once: true,
                }));
        }
        let _: GetPaymentCommandResult =
            self.wallet_call(from_wallet, |reply| WalletCommand::SendPayment {
                channel_id: tenant_channels[from_wallet],
                invoice: invoice_address.to_owned(),
                amount,
                payment_hash,
                use_trampoline,
                reply,
            })?;
        self.until("tenant-to-tenant hold invoice received", |s| {
            Ok((s
                .wallet_invoice_status_from_store(&tenant_ids[to_wallet], payment_hash)
                .unwrap_or(None)
                == Some(CkbInvoiceStatus::Received))
            .then_some(()))
        })?;
        self.wallet_call(to_wallet, |reply| WalletCommand::SettleInvoice {
            payment_hash,
            preimage,
            reply,
        })?;
        self.until("tenant-to-tenant payment succeeded", |s| {
            let paid = s
                .wallet_invoice_status_from_store(&tenant_ids[to_wallet], payment_hash)
                .unwrap_or(None)
                == Some(CkbInvoiceStatus::Paid);
            let payer_ok = s
                .wallet_payment_status_from_store(&tenant_ids[from_wallet], payment_hash)
                == Some(PaymentStatus::Success);
            Ok((paid && payer_ok).then_some(()))
        })?;
        if use_trampoline {
            self.coverage.hit("lsp_random_trampoline_payment");
        }
        self.runtime.note(format_args!(
            "lsp-random #{seq} {}->{} succeeded {payment_hash} amount={amount}",
            WALLET_HOSTS[from_wallet], WALLET_HOSTS[to_wallet]
        ));
        Ok(())
    }

    fn pick_public_payer(&mut self, candidates: &[usize], invoice: &str) -> Result<Option<usize>> {
        Ok(self
            .pick_public_payer_with_diagnostics(candidates, invoice)?
            .0)
    }

    fn pick_oversized_probe_payer(
        &mut self,
        lsp_node: usize,
        candidates: &[usize],
        invoice: &str,
        amount: u128,
    ) -> Result<(usize, Option<Edge>)> {
        let (payer, errors) = self.pick_public_payer_with_diagnostics(candidates, invoice)?;
        if let Some(payer) = payer {
            return Ok((payer, None));
        }

        // Replenish the topology only if the public wave either closed every LSP public
        // channel or drained every open LSP public channel's inbound liquidity below the probe amount.
        let has_usable_open_public_channel = self
            .runtime
            .store(lsp_node)?
            .get_all_channel_states()
            .iter()
            .any(|state| {
                if !state.is_public() || state.is_closed() || state.get_remote_balance() < amount {
                    return false;
                }
                let peer_insufficient = self
                    .runtime
                    .peers
                    .iter()
                    .position(|pk| *pk == state.remote_pubkey)
                    .is_some_and(|peer| {
                        let prefix = format!("{}: ", NAMES[peer]);
                        errors.iter().any(|err| {
                            err.starts_with(&prefix) && err.contains("Insufficient balance")
                        })
                    });
                !peer_insufficient
            });
        let all_liquidity_depleted = !errors.is_empty()
            && errors
                .iter()
                .all(|err| err.contains("Insufficient balance"));
        ensure!(
            !has_usable_open_public_channel || all_liquidity_depleted,
            "forced oversized SDK snapshot probe has no reachable public payer with usable open LSP public channels: {}",
            errors.join("; ")
        );
        let peer = candidates.iter().copied().find(|&peer| {
            self.runtime.node_available(peer) && self.runtime.link(peer, lsp_node)
        }).with_context(|| format!(
            "forced oversized SDK snapshot probe has no connected public peer to open a replacement channel: {}",
            errors.join("; ")
        ))?;
        self.runtime.note(format_args!(
            "opening replacement LSP public channel {}->{} for forced oversized SDK snapshot probe",
            NAMES[peer], NAMES[lsp_node]
        ));
        let edge =
            self.open_between(peer, lsp_node, FUNDING_AMOUNT, 0, true, OpeningFault::None)?;
        self.runtime.sync_gossip()?;

        let (payer, errors) = self.pick_public_payer_with_diagnostics(candidates, invoice)?;
        let payer = payer.with_context(|| format!(
            "forced oversized SDK snapshot probe has no reachable public payer after opening replacement LSP public channel: {}",
            errors.join("; ")
        ))?;
        Ok((payer, Some(edge)))
    }

    fn pick_public_payer_with_diagnostics(
        &mut self,
        candidates: &[usize],
        invoice: &str,
    ) -> Result<(Option<usize>, Vec<String>)> {
        let mut errors = Vec::new();
        for &payer in candidates {
            if !self.runtime.node_available(payer) {
                errors.push(format!("{} unavailable", NAMES[payer]));
                continue;
            }
            let mut reply = self.runtime.request(payer, |reply| {
                FiberActorCommand::SendPayment(
                    SendPaymentCommand {
                        invoice: Some(invoice.to_owned()),
                        dry_run: true,
                        ..Default::default()
                    },
                    reply,
                )
            })?;
            let result = self.until("dry-run public route to LSP", |_| receive(&mut reply))?;
            match result {
                Ok(_) => return Ok((Some(payer), errors)),
                Err(error) => errors.push(format!("{}: {error}", NAMES[payer])),
            }
        }
        Ok((None, errors))
    }

    fn sync_lsp_trampoline_gossip(&mut self, public_nodes: usize) -> Result<()> {
        let lsp_node = self.lsp_node()?;
        let lsp_pubkey = self.runtime.peers[lsp_node];
        let ann = self.until("LSP node announcement available", |s| {
            let store = s.runtime.store(lsp_node)?;
            Ok(store
                .get_latest_node_announcement(&lsp_pubkey)
                .filter(|node| node.features.supports_trampoline_routing()))
        })?;
        for node in 0..public_nodes {
            if node == lsp_node || !self.runtime.node_available(node) {
                continue;
            }
            let has_ann = self
                .runtime
                .store(node)
                .ok()
                .and_then(|s| s.get_latest_node_announcement(&lsp_pubkey))
                .is_some_and(|n| n.features.supports_trampoline_routing());
            if !has_ann {
                let slots = self.runtime.nodes.borrow();
                if let Some(live) = &slots[node].node {
                    send(
                        &live.actor,
                        NetworkActorMessage::new_event(PublicNetworkEvent::GossipMessageUpdates(
                            GossipMessageUpdates::new(vec![
                                BroadcastMessageWithTimestamp::NodeAnnouncement(ann.clone()),
                            ]),
                        )),
                    )?;
                }
            }
            self.wait_trampoline_ready(node, lsp_node)?;
        }
        Ok(())
    }

    pub(super) fn lsp_node(&self) -> Result<usize> {
        Ok(self.runtime.lsp_node.unwrap_or(FIXTURE_LSP_NODE))
    }

    pub(super) fn start_lsp_watchtower(&mut self) -> Result<()> {
        let lsp_node = self.lsp_node()?;
        if self.runtime.watchtowers.is_some() {
            self.tower(lsp_node)?.enabled.send_replace(true);
            let server = self.server_tower(lsp_node)?.clone();
            server.enabled.send_replace(true);
            self.until("LSP built-in watchtower started", |_| {
                Ok(server.actor.borrow().is_some().then_some(()))
            })?;
        }
        Ok(())
    }

    pub(super) fn wait_lsp_ready(&mut self) -> Result<()> {
        self.until("LSP service online", |s| {
            Ok(s.runtime.lsp_slot.borrow().is_some().then_some(()))
        })
    }

    pub(super) fn wait_wallet_online(&mut self, wallet: usize) -> Result<()> {
        self.until("external SDK wallet online", |s| {
            Ok(s.runtime.wallets.borrow()[wallet].online.then_some(()))
        })
    }

    fn ensure_wallet_online(&mut self, wallet: usize) -> Result<()> {
        if !self.runtime.wallets.borrow()[wallet].online {
            self.runtime.restart_wallet(wallet);
            self.wait_wallet_online(wallet)?;
        }
        Ok(())
    }

    pub(super) fn wait_trampoline_ready(&mut self, payer: usize, lsp: usize) -> Result<()> {
        let lsp_pubkey = self.runtime.peers[lsp];
        self.until("public payer learns LSP trampoline feature", |s| {
            let store = s.runtime.store(payer)?;
            let ready = store
                .get_latest_node_announcement(&lsp_pubkey)
                .is_some_and(|node| node.features.supports_trampoline_routing());
            Ok(ready.then_some(()))
        })
    }

    fn wallet_rpc(&self, wallet: usize) -> crate::lsp::LspRpcControl {
        self.runtime.wallets.borrow()[wallet].rpc.clone()
    }

    pub(super) fn wallet_call<T>(
        &mut self,
        wallet: usize,
        command: impl FnOnce(oneshot::Sender<Result<T>>) -> WalletCommand,
    ) -> Result<T> {
        if self.chaos.is_some() && self.runtime.lsp_actor().is_err() {
            self.until("LSP host online before wallet command", |s| {
                Ok(s.runtime.lsp_actor().is_ok().then_some(()))
            })?;
        }
        let mut rx = self.runtime.wallet_request(wallet, command)?;
        self.until("external SDK wallet command", |_| {
            receive(&mut rx)?.transpose()
        })
    }

    fn lsp_subscribe_raw(
        &mut self,
        bearer_token: Option<&str>,
        raw_request: &str,
    ) -> crate::lsp_runtime::SubscribeRawReply {
        let tx = {
            let slot = self.runtime.lsp_slot.borrow();
            slot.as_ref()
                .context("LSP runtime not running")?
                ._runtime
                .subscribe_tx
                .clone()
        };
        let (reply_tx, mut reply_rx) = oneshot::channel();
        tx.send((
            bearer_token.map(ToOwned::to_owned),
            raw_request.to_owned(),
            reply_tx,
        ))
        .map_err(|_| anyhow!("LSP subscribe_raw channel closed"))?;
        self.until("LSP subscribe_raw reply", |_| receive(&mut reply_rx))?
    }

    pub(super) fn lsp_call<T>(
        &mut self,
        command: impl FnOnce(ractor::RpcReplyPort<Result<T, String>>) -> LspServiceMessage,
    ) -> Result<T> {
        self.lsp_call_raw(command)?.map_err(|err| anyhow!(err))
    }

    fn lsp_call_raw<T>(
        &mut self,
        command: impl FnOnce(ractor::RpcReplyPort<Result<T, String>>) -> LspServiceMessage,
    ) -> Result<Result<T, String>> {
        if self.chaos.is_some() && self.runtime.lsp_actor().is_err() {
            self.until("LSP host online after chaos crash", |s| {
                Ok(s.runtime.lsp_actor().is_ok().then_some(()))
            })?;
        }
        let actor = self.runtime.lsp_actor()?;
        let (tx, mut rx) = oneshot::channel();
        actor
            .send_message(command(tx.into()))
            .map_err(|err| anyhow!("send LSP service command: {err}"))?;
        self.until("LSP service command", |_| receive(&mut rx))
    }

    fn lsp_delivery_now(&self, payment_hash: Hash256) -> Option<LspPaymentDelivery> {
        let lsp_node = self.lsp_node().ok()?;
        let store = self.runtime.store(lsp_node).ok()?;
        let lsp_store = store.namespaced(NodeNamespace::lsp_metadata());
        let mut list =
            fnn::lsp::LspPaymentDeliveryStore::list_lsp_payment_deliveries_by_payment_hash(
                &lsp_store,
                &payment_hash,
            )
            .ok()?;
        list.sort_by_key(|d| (!d.status.is_final(), d.updated_at));
        list.pop()
    }

    pub(super) fn wait_tenant_idle(&mut self, tenant_id: &TenantId) -> Result<()> {
        let lsp_node = self.lsp_node()?;
        self.until("hosted tenant channels idle", |s| {
            let store = s.runtime.store(lsp_node)?;
            let lsp_store = store.namespaced(NodeNamespace::lsp_metadata());
            let no_pending_deliveries =
                fnn::lsp::LspPaymentDeliveryStore::list_pending_lsp_payment_deliveries(&lsp_store)
                    .map(|list| list.iter().all(|d| d.tenant_id != *tenant_id))
                    .unwrap_or(false);
            let tenant_store = store.namespaced(NodeNamespace::hosted_tenant(tenant_id.as_str()));
            let channels =
                fnn::fiber::channel::ChannelActorStateStore::get_all_channel_states(&tenant_store);
            let idle = channels.iter().all(|c| {
                !c.tlc_state.waiting_ack
                    && !c.any_tlc_pending()
                    && !c.signing_context.is_awaiting_signature()
            });
            Ok((no_pending_deliveries && idle).then_some(()))
        })
    }

    fn evict_tenant_when_idle(&mut self, tenant_id: &TenantId) -> Result<()> {
        self.wait_tenant_idle(tenant_id)?;
        for _ in 0..50 {
            let status =
                self.lsp_call(|reply| LspServiceMessage::EvictTenant(tenant_id.clone(), reply))?;
            if status.runtime_status == fnn::lsp::TenantRuntimeStatus::Cold {
                return Ok(());
            }
            self.step()?;
        }
        anyhow::bail!("timed out evicting hosted tenant {tenant_id}")
    }

    pub(super) fn wait_tenant_channel_online(
        &mut self,
        tenant_id: &TenantId,
        channel_id: Hash256,
    ) -> Result<()> {
        let lsp_node = self.lsp_node()?;
        self.until("hosted tenant channel online on LSP", |s| {
            let lsp_ready = s
                .runtime
                .channel(lsp_node, &channel_id)
                .is_some_and(|state| {
                    state.state == ChannelState::ChannelReady
                        && state.connectivity_state == fnn::fiber::ChannelConnectivityState::Online
                });
            let tenant_ready = s.runtime.store(lsp_node).ok().is_some_and(|store| {
                let ts = store.namespaced(NodeNamespace::hosted_tenant(tenant_id.as_str()));
                fnn::fiber::channel::ChannelActorStateStore::get_channel_actor_state(
                    &ts,
                    &channel_id,
                )
                .is_some_and(|state| {
                    state.state == ChannelState::ChannelReady
                        && state.connectivity_state == fnn::fiber::ChannelConnectivityState::Online
                })
            });
            Ok((lsp_ready && tenant_ready).then_some(()))
        })
    }

    fn tenant_any_channel_awaiting_signature(&self, tenant_id: &TenantId) -> bool {
        let Ok(lsp_node) = self.lsp_node() else {
            return false;
        };
        let Ok(store) = self.runtime.store(lsp_node) else {
            return false;
        };
        let tenant_store = store.namespaced(NodeNamespace::hosted_tenant(tenant_id.as_str()));
        let lsp_pubkey = self.runtime.peers[lsp_node];
        fnn::fiber::channel::ChannelActorStateStore::get_channel_ids_by_pubkey(
            &tenant_store,
            &lsp_pubkey,
        )
        .into_iter()
        .any(|ch| {
            fnn::fiber::channel::ChannelActorStateStore::get_channel_actor_state(&tenant_store, &ch)
                .is_some_and(|st| st.signing_context.is_awaiting_signature())
        })
    }

    fn tenant_channel_awaiting_signature(&self, tenant_id: &TenantId, channel_id: Hash256) -> bool {
        let Ok(lsp_node) = self.lsp_node() else {
            return false;
        };
        let Ok(store) = self.runtime.store(lsp_node) else {
            return false;
        };
        let tenant_store = store.namespaced(NodeNamespace::hosted_tenant(tenant_id.as_str()));
        fnn::fiber::channel::ChannelActorStateStore::get_channel_actor_state(
            &tenant_store,
            &channel_id,
        )
        .is_some_and(|state| state.signing_context.is_awaiting_signature())
    }

    pub(super) fn wallet_invoice_status_from_store(
        &self,
        tenant_id: &TenantId,
        payment_hash: Hash256,
    ) -> Result<Option<CkbInvoiceStatus>> {
        let lsp_node = self.lsp_node()?;
        let store = self.runtime.store(lsp_node)?;
        let tenant_store = store.namespaced(NodeNamespace::hosted_tenant(tenant_id.as_str()));
        Ok(tenant_store.get_invoice_status(&payment_hash))
    }

    pub(super) fn wallet_payment_status_from_store(
        &self,
        tenant_id: &TenantId,
        payment_hash: Hash256,
    ) -> Option<PaymentStatus> {
        use fnn::fiber::payment::PaymentSessionExt;
        let lsp_node = self.lsp_node().ok()?;
        let store = self.runtime.store(lsp_node).ok()?;
        let tenant_store = store.namespaced(NodeNamespace::hosted_tenant(tenant_id.as_str()));
        fnn::fiber::graph::NetworkGraphStateStore::get_payment_session(&tenant_store, payment_hash)
            .map(|session| session.effective_status(&tenant_store))
    }

    pub(super) fn verify_lsp_indexes(
        &self,
        public_nodes: &[usize],
        tenants: &[TenantId],
    ) -> Result<()> {
        let lsp_node = self.lsp_node()?;
        for &node in public_nodes {
            if !self.runtime.node_available(node) {
                continue;
            }
            let store = self.runtime.store(node)?;
            simulation::verify_payment_hash_index(&store)
                .map_err(|err| anyhow!("{} payment-hash index: {err}", NAMES[node]))?;
        }
        let lsp_store = self.runtime.store(lsp_node)?;
        for tenant in tenants {
            let tenant_store = lsp_store.namespaced(NodeNamespace::hosted_tenant(tenant.as_str()));
            simulation::verify_payment_hash_index(&tenant_store)
                .map_err(|err| anyhow!("tenant {tenant} payment-hash index: {err}"))?;
        }
        Ok(())
    }

    pub(super) fn lsp_config_for_scenario() -> fnn::lsp::LspConfig {
        let mut config = fnn::lsp::LspConfig::default();
        config.max_buffer_duration_ms = LSP_BUFFER_DURATION_MS;
        config
    }

    fn arm_random_channel_tamper(&self, wallet: usize, rng: &mut StdRng) {
        let wallets = self.runtime.wallets.borrow();
        let Some(slot) = wallets.get(wallet) else {
            return;
        };
        if slot.sdk_fault.get().is_some() {
            return;
        }
        let mut policy = slot.sdk_policy.borrow_mut();
        if policy.lsp_tamper.is_some() {
            return;
        }
        let kind = match rng.random_range(0..6) {
            0 => LspTamperKind::CommitmentBalance { delta: 1 },
            1 => LspTamperKind::SettlementTlcAmount { delta: 1 },
            2 => LspTamperKind::SettlementTlcExpiry { delta: 1_000 },
            3 => LspTamperKind::DropFirstTlc,
            4 => LspTamperKind::ExcessWitnessTlcCount,
            _ => LspTamperKind::BadCommitmentNumber { delta: 1 },
        };
        policy.lsp_tamper = Some(kind);
    }

    fn maybe_arm_client_signer_attack(
        &self,
        wallet: usize,
        rng: &mut StdRng,
        order: &[u8; 3],
        bad_sig_before: u64,
        replay_before: u64,
        withhold_before: u64,
    ) {
        let wallets = self.runtime.wallets.borrow();
        let Some(slot) = wallets.get(wallet) else {
            return;
        };
        if slot.sdk_fault.get().is_some() {
            return;
        }
        let mut policy = slot.sdk_policy.borrow_mut();
        if policy.client_attack.is_some() {
            return;
        }
        let bad_sig_done = wallets
            .iter()
            .take(2)
            .map(|w| w.malicious_sdk_bad_sig_rejected)
            .sum::<u64>()
            > bad_sig_before;
        let replay_done = wallets
            .iter()
            .take(2)
            .map(|w| w.malicious_sdk_replay_rejected)
            .sum::<u64>()
            > replay_before;
        let withhold_done = wallets
            .iter()
            .take(2)
            .map(|w| w.malicious_sdk_withhold_handled)
            .sum::<u64>()
            > withhold_before;

        let chosen = order
            .iter()
            .copied()
            .find(|&kind| match kind {
                0 => !bad_sig_done,
                1 => !replay_done,
                _ => !withhold_done,
            })
            .or_else(|| rng.random_ratio(1, 3).then(|| rng.random_range(0..3)));
        let Some(kind) = chosen else {
            return;
        };
        policy.client_attack = Some(match kind {
            0 => ClientSignerAttack::CorruptSignature,
            1 => ClientSignerAttack::ReplayStaleRequestId,
            _ => ClientSignerAttack::WithholdMidPayment {
                remaining_polls: rng.random_range(2..=4),
            },
        });
    }

    fn clear_sdk_policies(&self) {
        let wallets = self.runtime.wallets.borrow();
        for slot in wallets.iter() {
            let mut policy = slot.sdk_policy.borrow_mut();
            policy.refusal = None;
            policy.poll_delay = Duration::ZERO;
            policy.sign_delay = Duration::ZERO;
            policy.watchtower_delay = Duration::ZERO;
            policy.lsp_tamper = None;
            policy.client_attack = None;
        }
    }
}

#[allow(dead_code)]
fn _assert_types(_: HostedTenantStatus, _: JsonPaymentStatus) {}
