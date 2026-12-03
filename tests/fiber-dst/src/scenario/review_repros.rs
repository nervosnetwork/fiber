//! DST reproductions and generalized probes for PR #1798 second-round review findings:
//! 1. `PartialMppPreimageLeak`: MPP manual hold invoice (`Received`) loses one shard (below
//!    invoice amount) -> `settle_invoice` must reject without persisting/leaking the preimage.
//! 2. `SinglePathQueuedFailWinnerRecovery`: single-path invoice with a competing TLC carrying
//!    a durable queued `RemoveTlcFail` + hold row must not block recovery of the valid committed
//!    winner on first restart.
//! 3. `LspEvictDuringCoopClose`: hosted tenant with a 0-TLC channel in `ChannelState::ShuttingDown`
//!    (cooperative close awaiting peer reply) must NOT be evicted as idle.
//! 4. `StoppedChannelHoldExpiryLoop`: stale `payment_hold_tlc` row pointing at a stopped closed
//!    channel whose received TLC has `removed_reason = Some(RemoveTlcFail(_))` (without
//!    `AppliedFlags::REMOVE`) must be retired on startup/expiry sweep.
//! 5. `ActorlessCloseWatchtowerLeak`: crash between persisting `ChannelState::Closed` and
//!    publishing `ChannelClosed` must still allow watchtower cleanup on replayed confirmation.

use anyhow::{Context, Result, ensure};
use fnn::fiber::channel::{
    ChannelActorStateStore, ChannelCommand, ChannelCommandWithId, RemoveTlcCommand, ShutdownCommand,
};
use fnn::fiber::payment::SendPaymentCommand;
use fnn::fiber::{ChannelState, FiberActorCommand, Hash256, HashAlgorithm, Privkey};
use fnn::fiber_types::{
    AppliedFlags, CloseFlags, InboundTlcStatus, NO_SHARED_SECRET, NodeId, RemoveTlcReason,
    RetryableTlcOperation, ShuttingDownFlags, TLCId, TlcErr, TlcErrPacket, TlcErrorCode, TlcStatus,
    WatchChannelKeys,
};
use fnn::invoice::{CkbInvoiceStatus, Currency, InvoiceBuilder, InvoiceStore, PreimageStore};
use fnn::lsp::LspServiceMessage;
use fnn::watchtower::WatchtowerStore;
use secp256k1::SECP256K1;

use crate::lsp::WalletCommand;

use super::faults::Fault;
use super::funding::OpeningFault;
use super::{Driver, FUNDING_AMOUNT, receive};

const TENANT_FUNDING_AMOUNT: u128 = 50_000 * 100_000_000;

impl Driver {
    /// Review #1: When a 1,000-unit MPP manual hold invoice is `Received` and one 400-unit shard
    /// fails (leaving only 600 collectible), `settle_invoice` must reject and expire the invoice
    /// without persisting/revealing the preimage.
    pub(super) fn probe_partial_mpp_preimage_leak(&mut self) -> Result<()> {
        let ch_direct = self.public_edge(0, 1, 700 * 100_000_000, 0)?.channel;
        let _ch_hop1 = self.public_edge(0, 2, 500 * 100_000_000, 0)?.channel;
        let ch_hop2 = self.public_edge(2, 1, 500 * 100_000_000, 0)?.channel;

        let payee_key = Privkey::from([2u8; 32]);
        let preimage = Hash256::from([0xA1; 32]);
        let payment_hash: Hash256 = HashAlgorithm::CkbHash.hash(preimage).into();
        let invoice = InvoiceBuilder::new(Currency::Fibd)
            .amount(Some(1_000 * 100_000_000))
            .payment_hash(payment_hash)
            .payment_secret(Hash256::from([0xB1; 32]))
            .allow_mpp(true)
            .expiry_time(std::time::Duration::from_secs(3600))
            .payee_pub_key(self.runtime.peers[1].into())
            .build_with_sign(|msg| SECP256K1.sign_ecdsa_recoverable(msg, &payee_key.0))?;
        self.runtime
            .store(1)?
            .insert_invoice(invoice.clone(), None)?;

        let sent = self.pay(
            0,
            SendPaymentCommand {
                invoice: Some(invoice.to_string()),
                allow_self_payment: false,
                max_parts: Some(2),
                ..Default::default()
            },
        )?;
        ensure!(sent == payment_hash);

        self.until(
            "Node 1 receives both MPP shards and transitions invoice to Received",
            |s| {
                let status = s.runtime.store(1)?.get_invoice_status(&payment_hash);
                let holds = s.runtime.store(1)?.get_payment_hold_tlcs(payment_hash);
                Ok((status == Some(CkbInvoiceStatus::Received) && holds.len() >= 2).then_some(()))
            },
        )?;

        // Fail the smaller shard (on ch_hop2) while keeping the larger shard (ch_direct) alive,
        // then immediately call `settle_invoice` with the preimage.
        let hop2_tlc_id = self
            .runtime
            .store(1)?
            .get_payment_hold_tlcs(payment_hash)
            .into_iter()
            .find(|row| row.channel_id == ch_hop2)
            .context("expected MPP shard hold row on ch_hop2")?
            .tlc_id;
        let mut remove_reply = self.runtime.request(1, |reply| {
            FiberActorCommand::ControlFiberChannel(ChannelCommandWithId {
                channel_id: ch_hop2,
                command: ChannelCommand::RemoveTlc(
                    RemoveTlcCommand {
                        id: hop2_tlc_id,
                        reason: RemoveTlcReason::RemoveTlcFail(TlcErrPacket::new(
                            TlcErr::new(TlcErrorCode::ExpiryTooSoon),
                            &NO_SHARED_SECRET,
                        )),
                    },
                    reply,
                ),
            })
        })?;
        let remove_res = self.until("Node 1 removes failed MPP shard on ch_hop2", |_| {
            receive(&mut remove_reply)
        })?;
        ensure!(remove_res.is_ok(), "RemoveTlc failed: {remove_res:?}");
        self.until("Node 1 drops failed MPP shard hold row on ch_hop2", |s| {
            let holds = s.runtime.store(1)?.get_payment_hold_tlcs(payment_hash);
            Ok(holds
                .iter()
                .all(|row| row.channel_id != ch_hop2)
                .then_some(()))
        })?;
        let _ = ch_direct;

        // Now only the surviving shard (< 1,000,000 invoice amount) remains.
        // Calling `SettleInvoice` MUST reject and MUST NOT persist/leak the preimage!
        let mut settle_reply = self.runtime.request(1, |reply| {
            FiberActorCommand::SettleInvoice(payment_hash, preimage, reply)
        })?;
        let settle_res = self.until(
            "Node 1 replies to SettleInvoice on underpaid MPP set",
            |_| receive(&mut settle_reply),
        )?;
        ensure!(
            settle_res.is_err(),
            "BUG REPRODUCED (Review #1): SettleInvoice succeeded and leaked preimage when surviving MPP shard is below invoice amount (status={:?}, has_preimage={})",
            self.runtime.store(1)?.get_invoice_status(&payment_hash),
            self.runtime.store(1)?.get_preimage(&payment_hash).is_some()
        );
        ensure!(
            self.runtime.store(1)?.get_preimage(&payment_hash).is_none(),
            "BUG REPRODUCED (Review #1): preimage was persisted despite underpaid surviving MPP shard!"
        );
        ensure!(
            self.runtime.store(1)?.get_invoice_status(&payment_hash)
                == Some(CkbInvoiceStatus::Expired),
            "expected underpaid Received MPP invoice to transition to Expired"
        );
        self.runtime.note("Probe PartialMppPreimageLeak passed");
        Ok(())
    }

    /// Review #2: Single-path invoice recovery must exclude competing TLCs that already carry a
    /// durable queued `RemoveTlcFail`, so a valid committed winner missing its hold row is
    /// recovered on the first restart.
    pub(super) fn probe_single_path_queued_fail_winner_recovery(&mut self) -> Result<()> {
        let ch_winner = self
            .open_between(0, 1, FUNDING_AMOUNT, 0, false, OpeningFault::None)?
            .channel;
        let ch_competitor = self
            .open_between(2, 1, FUNDING_AMOUNT, 0, false, OpeningFault::None)?
            .channel;
        let funding_winner = self
            .runtime
            .channel(0, &ch_winner)
            .context("missing ch_winner")?
            .get_funding_transaction_outpoint()
            .context("missing funding outpoint on ch_winner")?;

        let preimage = Hash256::from([0xA2; 32]);
        let payment_hash: Hash256 = HashAlgorithm::CkbHash.hash(preimage).into();
        let amount = 500_000u128;
        let invoice = self.create_public_hold_invoice(1, amount, payment_hash)?;
        self.send_direct_routed_payment(
            0,
            1,
            funding_winner,
            invoice.clone(),
            amount,
            payment_hash,
        )?;

        self.until("Node 1 commits winner TLC on ch_winner", |s| {
            let ch = s.runtime.channel(1, &ch_winner);
            let holds = s.runtime.store(1)?.get_payment_hold_tlcs(payment_hash);
            Ok((ch.is_some_and(|st| {
                !st.tlc_state.waiting_ack
                    && st
                        .tlc_state
                        .received_tlcs
                        .tlcs
                        .iter()
                        .any(|t| t.payment_hash == payment_hash)
            }) && !holds.is_empty())
            .then_some(()))
        })?;

        // Write the exact v0.11.0-rc2 on-disk crash layout and immediately crash Node 1 (zero steps
        // in between so the live actor cannot overwrite the persisted rows):
        // - Invoice is still Open
        // - ch_winner has the valid committed TLC WITHOUT a hold row
        // - ch_competitor has a competing committed TLC WITH a queued RemoveTlcFail AND a hold row
        let store1 = self.runtime.store(1)?;
        let winner_hold = store1
            .get_payment_hold_tlcs(payment_hash)
            .into_iter()
            .find(|r| r.channel_id == ch_winner)
            .context("winner hold row missing")?;
        store1.remove_payment_hold_tlc(&payment_hash, &ch_winner, winner_hold.tlc_id);

        let mut comp_state = store1
            .get_channel_actor_state(&ch_competitor)
            .context("missing ch_competitor state")?;
        let comp_tlc_id = 0u64;
        let comp_tlc = fnn::fiber_types::TlcInfo {
            upstream_tlc_key: None,
            status: TlcStatus::Inbound(InboundTlcStatus::Committed),
            tlc_id: TLCId::Received(comp_tlc_id),
            amount,
            payment_hash,
            total_amount: None,
            payment_secret: None,
            attempt_id: None,
            expiry: self.clock_ms() + 600_000,
            hash_algorithm: HashAlgorithm::CkbHash,
            onion_packet: None,
            shared_secret: [0x22; 32],
            is_trampoline_hop: false,
            created_at: fnn::fiber_types::CommitmentNumbers::default(),
            removed_reason: None,
            removed_confirmed_at: None,
            applied_flags: AppliedFlags::ADD,
            forwarding_tlc: None,
        };
        comp_state.tlc_state.add_received_tlc(comp_tlc);
        comp_state
            .retryable_tlc_operations
            .push_back(RetryableTlcOperation::RemoveTlc(
                TLCId::Received(comp_tlc_id),
                RemoveTlcReason::RemoveTlcFail(TlcErrPacket::new(
                    TlcErr::new(TlcErrorCode::HoldTlcTimeout),
                    &NO_SHARED_SECRET,
                )),
            ));
        store1.insert_channel_actor_state(comp_state);
        store1.insert_payment_hold_tlc(
            payment_hash,
            fnn::fiber::types::HoldTlc {
                channel_id: ch_competitor,
                tlc_id: comp_tlc_id,
                hold_expire_at: winner_hold.hold_expire_at,
            },
        );
        // Reset invoice status back to Open (crash before Open -> Received transition).
        store1.update_invoice_status(&payment_hash, CkbInvoiceStatus::Open)?;
        drop(store1);

        // Crash and restart Node 1. On first restart, startup recovery must ignore the queued-fail
        // competitor and recover ch_winner's valid committed TLC into payment_hold_tlcs.
        let crash1 = Fault::Crash(1).inject(&mut self.runtime)?;
        for _ in 0..3 {
            self.step()?;
        }
        crash1.heal(&mut self.runtime);
        self.until("Node 1 restarts", |s| {
            Ok(s.runtime.node_available(1).then_some(()))
        })?;
        for _ in 0..80 {
            self.step()?;
        }

        let holds_after = self.runtime.store(1)?.get_payment_hold_tlcs(payment_hash);
        let winner_recovered = holds_after
            .iter()
            .any(|row| row.channel_id == ch_winner && row.tlc_id == winner_hold.tlc_id);
        ensure!(
            winner_recovered,
            "BUG REPRODUCED (Review #2): startup recovery accepted queued-fail competitor as single-path winner and skipped valid committed winner on ch_winner (holds_after={holds_after:?})"
        );
        self.runtime
            .note("Probe SinglePathQueuedFailWinnerRecovery passed");
        Ok(())
    }

    /// Review #3: A hosted tenant with 0 TLCs whose channel is in `ChannelState::ShuttingDown`
    /// (cooperative close awaiting peer reply) must NOT be evicted as idle.
    pub(super) fn probe_lsp_evict_during_coop_close(&mut self) -> Result<()> {
        let lsp_node = self.runtime.lsp_node.context("missing LSP node")?;
        self.start_lsp_watchtower()?;
        self.start_all_watchtowers(2)?;
        let _public_edge = self.public_edge(0, lsp_node, FUNDING_AMOUNT, 0)?;
        self.wait_trampoline_ready(0, lsp_node)?;
        self.wait_wallet_online(0)?;

        let tenant_id = self.wallet_call(0, |reply| WalletCommand::Register { reply })?;
        let ch_ok = self.wallet_call(0, |reply| WalletCommand::OpenChannel {
            funding_amount: TENANT_FUNDING_AMOUNT,
            reply,
        })?;
        self.wait_tenant_channel_online(&tenant_id, ch_ok)?;

        // Put the 0-TLC tenant channel into `ShuttingDown` (cooperative close awaiting peer reply).
        let store = self.runtime.store(lsp_node)?;
        let tenant_store =
            store.namespaced(fnn::store::NodeNamespace::hosted_tenant(tenant_id.as_str()));
        let mut tenant_ch = tenant_store
            .get_channel_actor_state(&ch_ok)
            .context("missing tenant channel state")?;
        tenant_ch.state = ChannelState::ShuttingDown(ShuttingDownFlags::empty());
        tenant_store.insert_channel_actor_state(tenant_ch);

        // Attempt idle eviction while the tenant has an outstanding cooperative close handshake.
        let evict_res = self.exhaustion_lsp_call_raw(|reply| {
            LspServiceMessage::EvictTenant(tenant_id.clone(), reply)
        })?;
        ensure!(
            evict_res.is_err(),
            "BUG REPRODUCED (Review #3): EvictTenant stopped a 0-TLC tenant while its channel {ch_ok} was in ChannelState::ShuttingDown (cooperative close in progress)!"
        );
        self.runtime.note("Probe LspEvictDuringCoopClose passed");
        Ok(())
    }

    /// Review #4: A stale `payment_hold_tlc` row pointing at a stopped closed channel whose
    /// received TLC has `removed_reason = Some(RemoveTlcFail(_))` (without `AppliedFlags::REMOVE`)
    /// must be retired by `is_hold_tlc_row_stale_in_channel` instead of retrying forever.
    pub(super) fn probe_stopped_channel_hold_expiry_loop(&mut self) -> Result<()> {
        let ch = self
            .open_between(0, 1, FUNDING_AMOUNT, 0, false, OpeningFault::None)?
            .channel;
        let funding = self
            .runtime
            .channel(0, &ch)
            .context("missing ch on Node 0")?
            .get_funding_transaction_outpoint()
            .context("missing funding outpoint")?;
        let preimage = Hash256::from([0xA4; 32]);
        let payment_hash: Hash256 = HashAlgorithm::CkbHash.hash(preimage).into();
        let amount = 250_000u128;
        let invoice = self.create_public_hold_invoice(1, amount, payment_hash)?;
        self.send_direct_routed_payment(0, 1, funding, invoice, amount, payment_hash)?;

        self.until("Node 1 indexes hold TLC on ch", |s| {
            Ok((!s
                .runtime
                .store(1)?
                .get_payment_hold_tlcs(payment_hash)
                .is_empty())
            .then_some(()))
        })?;

        // Write the exact post-crash force-close on-disk state and immediately crash Node 1:
        // finalize_closed_retryable_tlc_operations copied RemoveTlcFail into tlc.removed_reason
        // WITHOUT setting AppliedFlags::REMOVE, invoice is Cancelled, and channel is Closed (stopped).
        let store1 = self.runtime.store(1)?;
        let mut ch_state = store1
            .get_channel_actor_state(&ch)
            .context("missing ch state on Node 1")?;
        let tlc = ch_state
            .tlc_state
            .received_tlcs
            .tlcs
            .iter_mut()
            .find(|t| t.payment_hash == payment_hash)
            .context("missing received TLC on ch")?;
        tlc.removed_reason = Some(RemoveTlcReason::RemoveTlcFail(TlcErrPacket::new(
            TlcErr::new(TlcErrorCode::InvoiceCancelled),
            &NO_SHARED_SECRET,
        )));
        tlc.applied_flags.remove(AppliedFlags::REMOVE);
        ch_state.state = ChannelState::Closed(CloseFlags::UNCOOPERATIVE_LOCAL);
        store1.insert_channel_actor_state(ch_state);
        store1.update_invoice_status(&payment_hash, CkbInvoiceStatus::Cancelled)?;
        drop(store1);

        // Crash and restart Node 1 so retry_hold_tlc_sets sweeps the hold row against the stopped channel.
        let crash1 = Fault::Crash(1).inject(&mut self.runtime)?;
        for _ in 0..3 {
            self.step()?;
        }
        crash1.heal(&mut self.runtime);
        self.until("Node 1 restarts", |s| {
            Ok(s.runtime.node_available(1).then_some(()))
        })?;
        for _ in 0..80 {
            self.step()?;
        }

        let remaining = self.runtime.store(1)?.get_payment_hold_tlcs(payment_hash);
        ensure!(
            remaining.is_empty(),
            "BUG REPRODUCED (Review #4): stale hold row survived startup sweep on stopped Closed channel because is_hold_tlc_row_stale_in_channel required AppliedFlags::REMOVE (remaining={remaining:?})"
        );
        self.runtime
            .note("Probe StoppedChannelHoldExpiryLoop passed");
        Ok(())
    }

    /// Review #8: If a node crashes after persisting `ChannelState::Closed` for an actorless
    /// cooperative close but before publishing `ChannelClosed` to the watchtower, replaying the
    /// close confirmation on restart must still clean up the watchtower watch.
    pub(super) fn probe_actorless_close_watchtower_leak(&mut self) -> Result<()> {
        self.start_all_watchtowers(2)?;
        let ch = self
            .open_between(0, 1, FUNDING_AMOUNT, 0, false, OpeningFault::None)?
            .channel;

        // Wait until watchtower registers the channel watch and capture its original record.
        let orig_watch = self.until("Node 0 watchtower registers channel watch", |s| {
            Ok(s.runtime
                .store(0)?
                .get_watch_channels()
                .into_iter()
                .find(|w| w.channel_id == ch))
        })?;

        // Cooperatively close the channel and wait for both sides to close.
        let close_reply = self.runtime.request(0, |reply| {
            FiberActorCommand::ControlFiberChannel(ChannelCommandWithId {
                channel_id: ch,
                command: ChannelCommand::Shutdown(
                    ShutdownCommand {
                        force: false,
                        close_script: None,
                        fee_rate: None,
                    },
                    reply,
                ),
            })
        })?;
        self.reply("Node 0 initiates cooperative close", close_reply)?;

        self.until("Node 0 channel closes cooperatively on-chain", |s| {
            let closed = s
                .runtime
                .channel(0, &ch)
                .is_some_and(|st| matches!(st.state, ChannelState::Closed(_)));
            Ok(closed.then_some(()))
        })?;
        let close_tx_hash = self
            .runtime
            .channel(0, &ch)
            .and_then(|st| st.shutdown_transaction_hash.clone())
            .context("missing persisted shutdown_transaction_hash on closed channel")?;

        // Emulate a crash between persisting `ChannelState::Closed` and delivering `ChannelClosed`
        // to the watchtower: clear the recorded first `ChannelClosed` event (simulating crash
        // before it was published) and re-insert the watch entry, then restart Node 0 and replay.
        self.runtime.nodes.borrow_mut()[0].closed_events.clear();
        let store0 = self.runtime.store(0)?;
        let node0_id = NodeId::local();
        let local_settlement = match orig_watch.local_settlement_key.clone() {
            Some(privkey) => fnn::fiber_types::SettlementKey::Local(privkey),
            None => fnn::fiber_types::SettlementKey::External(
                orig_watch
                    .local_settlement_key_pubkey
                    .context("missing local_settlement_key_pubkey")?,
            ),
        };
        store0.insert_watch_channel(
            node0_id,
            ch,
            orig_watch.funding_udt_type_script.clone(),
            WatchChannelKeys {
                local_settlement,
                remote_settlement: orig_watch.remote_settlement_key,
                local_funding: orig_watch.local_funding_pubkey,
                remote_funding: orig_watch.remote_funding_pubkey,
            },
            orig_watch.local_settlement_data.clone(),
            orig_watch.channel_features,
        );

        let crash0 = Fault::Crash(0).inject(&mut self.runtime)?;
        for _ in 0..3 {
            self.step()?;
        }
        crash0.heal(&mut self.runtime);
        self.until("Node 0 restarts after cooperative close", |s| {
            Ok(s.runtime.node_available(0).then_some(()))
        })?;
        self.start_all_watchtowers(2)?;

        let peer1 = self.runtime.peers[1];
        {
            let slots = self.runtime.nodes.borrow();
            let net = &slots[0]
                .node
                .as_ref()
                .context("Node 0 offline before replayed ClosingTransactionConfirmed")?
                .actor;
            net.send_message(fnn::fiber::NetworkActorMessage::Fiber(
                fnn::fiber::FiberActorMessage::new_event(
                    fnn::fiber::FiberActorEvent::ClosingTransactionConfirmed(
                        peer1,
                        ch,
                        close_tx_hash.into(),
                        false,
                        false,
                    ),
                ),
            ))
            .map_err(|err| anyhow::anyhow!("send ClosingTransactionConfirmed: {err}"))?;
        }
        for _ in 0..80 {
            self.step()?;
        }

        let still_watched = self
            .runtime
            .store(0)?
            .get_watch_channels()
            .iter()
            .any(|w| w.channel_id == ch);
        ensure!(
            !still_watched,
            "BUG REPRODUCED (Review #8): replayed ClosingTransactionConfirmed for an already-durably-Closed channel was suppressed by `already_durably_closed`, leaking watchtower watch for {ch}!"
        );
        self.runtime
            .note("Probe ActorlessCloseWatchtowerLeak passed");
        Ok(())
    }
}
