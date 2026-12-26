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

use anyhow::{ensure, Context, Result};
use fnn::fiber::channel::{
    ChannelActorStateStore, ChannelCommand, ChannelCommandWithId, RemoveTlcCommand, ShutdownCommand,
};
use fnn::fiber::payment::SendPaymentCommand;
use fnn::fiber::{ChannelState, FiberActorCommand, Hash256, HashAlgorithm, Privkey};
use fnn::fiber_types::{
    AppliedFlags, CloseFlags, InboundTlcStatus, NodeId, RemoveTlcReason, RetryableTlcOperation,
    ShuttingDownFlags, TLCId, TlcErr, TlcErrPacket, TlcErrorCode, TlcStatus, WatchChannelKeys,
    NO_SHARED_SECRET,
};
use fnn::invoice::{CkbInvoiceStatus, Currency, InvoiceBuilder, InvoiceStore, PreimageStore};
use fnn::lsp::LspServiceMessage;
use fnn::watchtower::WatchtowerStore;
use secp256k1::SECP256K1;

use crate::lsp::WalletCommand;

use super::faults::Fault;
use super::funding::OpeningFault;
use super::{receive, Driver, FUNDING_AMOUNT};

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
        comp_state.tlc_state.received_tlcs.next_tlc_id = comp_state
            .tlc_state
            .received_tlcs
            .next_tlc_id
            .max(comp_tlc_id + 1);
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
        self.runtime.invalidate_shadow_invoice(1, &payment_hash);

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
        let orig_state = store1
            .get_channel_actor_state(&ch)
            .context("missing ch state on Node 1")?;
        let mut ch_state = orig_state.clone();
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
        // Restore the synthetic DB-only Closed(UNCOOPERATIVE_LOCAL) mutation so global
        // OnChainConservationOracle sees consistent on-disk vs on-chain UTXO state.
        self.runtime.invalidate_shadow_channel(1, &ch);
        self.runtime.store(1)?.insert_channel_actor_state(orig_state);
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

    /// Review #9: Rejected JSON-RPC notifications targeting context-scoped methods must stay
    /// silent (no `id: null` error frame on single notifications, and no `Invalid request` error
    /// on notification-only batches).
    pub(super) fn probe_rpc_notification_silent(&mut self) -> Result<()> {
        use fnn::rpc::biscuit::BiscuitAuth;
        use fnn::rpc::middleware::BiscuitAuthMiddleware;
        use jsonrpsee::core::middleware::{Batch, BatchEntry, Notification};
        use jsonrpsee::server::middleware::rpc::RpcServiceT;
        use jsonrpsee::types::{ErrorCode, Id, Request};
        use jsonrpsee::MethodResponse;
        use std::sync::Arc;

        #[derive(Clone)]
        struct StubRpcService;
        #[allow(clippy::manual_async_fn)]
        impl RpcServiceT for StubRpcService {
            type MethodResponse = MethodResponse;
            type BatchResponse = MethodResponse;
            type NotificationResponse = MethodResponse;

            fn call<'a>(
                &self,
                req: Request<'a>,
            ) -> impl std::future::Future<Output = Self::MethodResponse> + Send + 'a {
                async move {
                    MethodResponse::response(
                        req.id,
                        jsonrpsee::ResponsePayload::success("ok"),
                        usize::MAX,
                    )
                }
            }

            fn batch<'a>(
                &self,
                batch: Batch<'a>,
            ) -> impl std::future::Future<Output = Self::BatchResponse> + Send + 'a {
                async move {
                    if batch.is_empty() {
                        // Matches jsonrpsee's real RpcService: an empty batch yields InvalidRequest.
                        MethodResponse::error(Id::Null, ErrorCode::InvalidRequest)
                    } else {
                        MethodResponse::notification()
                    }
                }
            }

            fn notification<'a>(
                &self,
                _n: Notification<'a>,
            ) -> impl std::future::Future<Output = Self::NotificationResponse> + Send + 'a
            {
                async move { MethodResponse::notification() }
            }
        }

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;

        let auth = Arc::new(BiscuitAuth::without_pubkey());
        let middleware = BiscuitAuthMiddleware {
            headers: Default::default(),
            inner: StubRpcService,
            auth,
            enable_auth: false,
        };

        // Case 1: Single notification targeting context-scoped `create_watch_channel` must be silent.
        let single_resp = rt.block_on(async {
            let notif = Notification::new("create_watch_channel".into(), None);
            middleware.notification(notif).await
        });
        ensure!(
            single_resp.is_notification(),
            "BUG REPRODUCED (Review #9): rejected JSON-RPC notification emitted a wire response instead of staying silent: {}",
            single_resp.as_json().get()
        );

        // Case 2: Notification-only batch targeting context-scoped `create_watch_channel` must be silent
        // (must NOT emit `Invalid request` for an empty filtered batch).
        let batch_resp = rt.block_on(async {
            let batch = Batch::from(vec![Ok(BatchEntry::Notification(Notification::new(
                "create_watch_channel".into(),
                None,
            )))]);
            middleware.batch(batch).await
        });
        ensure!(
            batch_resp.is_notification(),
            "BUG REPRODUCED (Review #9): batch of only rejected JSON-RPC notifications emitted an error response instead of staying silent: {}",
            batch_resp.as_json().get()
        );

        self.runtime.note("Probe RpcNotificationSilent passed");
        Ok(())
    }

    /// Review #10: If a funding cell was previously cached as spent in
    /// `verified_spent_channel_outpoints`, and a CKB reorganization restores that funding cell,
    /// a subsequent sync page carrying the restored `ChannelAnnouncement` + `ChannelUpdate` must
    /// NOT drop the `ChannelUpdate` using the stale spent cache.
    pub(super) fn probe_gossip_reorg_spent_funding_cell(&mut self) -> Result<()> {
        use ckb_types::core::TransactionBuilder;
        use ckb_types::packed::{Bytes, CellInput, CellOutput, OutPoint};
        use ckb_types::prelude::*;
        use fnn::ckb::contracts::{get_script_by_contract, Contract};
        use fnn::ckb::tests::test_utils::{MockChainActor, MockChainState, MockCkbChainClient};
        use fnn::fiber::gossip::GossipMessageStore;
        use fnn::fiber::network::get_chain_hash;
        use fnn::fiber::types::{
            BroadcastMessage, ChannelAnnouncement, ChannelUpdate, ChannelUpdateChannelFlags,
            ChannelUpdateMessageFlags, Cursor,
        };
        use fnn::fiber::SchnorrSignature;
        use fnn::simulation::{
            GossipConfig, GossipMessage, GossipPolicyConfig, GossipService,
            SimulatedGossipTransport, TentacleSessionId,
        };
        use fnn::store::open_store_with_migration;
        use ractor::{Actor, ActorProcessingErr, ActorRef};
        use std::sync::{Arc, RwLock};
        use std::time::Duration;

        struct NoopSup;
        #[async_trait::async_trait]
        impl Actor for NoopSup {
            type Msg = ();
            type State = ();
            type Arguments = ();
            async fn pre_start(
                &self,
                _myself: ActorRef<Self::Msg>,
                _args: Self::Arguments,
            ) -> std::result::Result<Self::State, ActorProcessingErr> {
                Ok(())
            }
        }
        struct NoopTransport;
        impl SimulatedGossipTransport for NoopTransport {
            fn send_gossip(
                &self,
                _session_id: TentacleSessionId,
                _message: GossipMessage,
            ) -> fnn::Result<()> {
                Ok(())
            }
        }

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()?;
        let tick_rt = |rt: &tokio::runtime::Runtime, dur: Duration| {
            rt.block_on(async {
                tokio::task::yield_now().await;
                tokio::time::sleep(dur).await;
                tokio::task::yield_now().await;
            });
        };

        let gossip_dir = self.runtime.storage_root.join("gossip-reorg-spent");
        std::fs::create_dir_all(&gossip_dir)?;
        let _disk = crate::sqlite_vfs::SimulatedDisk::new_in_memory(&gossip_dir)
            .map_err(|e| anyhow::anyhow!(e))?;
        let store =
            open_store_with_migration(&gossip_dir, true, 0, Box::new(|_| true), Box::new(|_| {}))
                .map_err(|e| anyhow::anyhow!("open_store_with_migration failed: {e}"))?;
        let mock_chain_state = Arc::new(RwLock::new(MockChainState::new()));
        let chain_client = MockCkbChainClient::new(mock_chain_state.clone());

        let victim_pk = Privkey::from([0x11; 32]).pubkey();
        let peer_pk = Privkey::from([0x21; 32]).pubkey();

        let (_sup, _sup_h, _chain_actor, _chain_h, _svc, handle) = rt.block_on(async {
            let (sup, sup_h) = Actor::spawn(None, NoopSup, ()).await?;
            let (chain_actor, chain_h) = Actor::spawn(
                None,
                MockChainActor::new(),
                (None, mock_chain_state.clone()),
            )
            .await?;
            let cfg = GossipConfig::simulation(
                victim_pk,
                Duration::from_millis(200),
                GossipPolicyConfig::default(),
            );
            let (svc, handle) = GossipService::start_simulated(
                cfg,
                store.clone(),
                chain_actor.clone(),
                chain_client.clone(),
                None,
                sup.get_cell(),
                Arc::new(NoopTransport),
            )
            .await;
            Ok::<_, anyhow::Error>((sup, sup_h, chain_actor, chain_h, svc, handle))
        })?;

        let chain_hash = get_chain_hash();
        let ch_node1_key = Privkey::from([0x61; 32]);
        let ch_node2_key = Privkey::from([0x62; 32]);
        let ckb_kp = secp256k1::Keypair::from_secret_key(SECP256K1, &Privkey::from([0x71; 32]).0);
        let pubkey_hash = HashAlgorithm::CkbHash.hash(ckb_kp.x_only_public_key().0.serialize());
        let funding_lock = get_script_by_contract(Contract::FundingLock, &pubkey_hash[0..20]);
        let capacity = 1000 * 100_000_000u64;

        let funding_tx = TransactionBuilder::default()
            .output(
                CellOutput::new_builder()
                    .capacity(capacity)
                    .lock(funding_lock)
                    .build(),
            )
            .output_data(Bytes::default())
            .build();
        let outpoint = OutPoint::new(funding_tx.hash(), 0);
        let spend_tx = TransactionBuilder::default()
            .input(CellInput::new(outpoint.clone(), 0))
            .output(CellOutput::new_builder().capacity(capacity).build())
            .output_data(Bytes::default())
            .build();
        let spend_hash: Hash256 = spend_tx.hash().into();

        // 1. Commit funding tx AND spend tx so the funding cell is initially spent.
        {
            let mut st = mock_chain_state.write().unwrap();
            let f_hash: Hash256 = funding_tx.hash().into();
            st.txs.insert(
                f_hash,
                fnn::ckb::client::GetTxResponse {
                    transaction: Some(funding_tx.clone()),
                    tx_status: ckb_types::core::tx_pool::TxStatus::Committed(
                        1,
                        ckb_types::H256([1; 32]),
                        1000,
                    ),
                },
            );
            st.txs.insert(
                spend_hash,
                fnn::ckb::client::GetTxResponse {
                    transaction: Some(spend_tx.clone()),
                    tx_status: ckb_types::core::tx_pool::TxStatus::Committed(
                        2,
                        ckb_types::H256([2; 32]),
                        2000,
                    ),
                },
            );
        }

        let mut ca = ChannelAnnouncement {
            node1_signature: None,
            node2_signature: None,
            ckb_signature: None,
            features: 0,
            chain_hash,
            channel_outpoint: outpoint.clone(),
            node1_id: ch_node1_key.pubkey(),
            node2_id: ch_node2_key.pubkey(),
            ckb_key: ckb_kp.x_only_public_key().0,
            capacity: capacity as u128,
            udt_type_script: None,
        };
        let ca_msg = ca.message_to_sign();
        ca.node1_signature = Some(ch_node1_key.sign(ca_msg));
        ca.node2_signature = Some(ch_node2_key.sign(ca_msg));
        ca.ckb_signature = Some(SchnorrSignature(
            SECP256K1.sign_schnorr_no_aux_rand(&ca_msg, &ckb_kp),
        ));

        let now_ms = self.clock_ms();
        let mut cu = ChannelUpdate {
            signature: None,
            chain_hash,
            channel_outpoint: outpoint.clone(),
            timestamp: now_ms,
            message_flags: ChannelUpdateMessageFlags::UPDATE_OF_NODE1,
            channel_flags: ChannelUpdateChannelFlags::empty(),
            tlc_expiry_delta: 14_400_000,
            tlc_minimum_value: 0,
            tlc_fee_proportional_millionths: 1000,
        };
        cu.signature = Some(ch_node1_key.sign(cu.message_to_sign()));

        // Connect peer and deliver ChannelAnnouncement while funding cell is spent -> caches
        // `outpoint` in `verified_spent_channel_outpoints`.
        let session_id = TentacleSessionId::new(1);
        handle
            .peer_connected(peer_pk, session_id, false)
            .map_err(|e| anyhow::anyhow!(e))?;
        for _ in 0..5 {
            tick_rt(&rt, Duration::from_millis(20));
        }
        handle
            .receive_message(
                peer_pk,
                GossipMessage::BroadcastMessagesFilterResult(
                    fnn::fiber::types::BroadcastMessagesFilterResult {
                        messages: vec![BroadcastMessage::ChannelAnnouncement(ca.clone())],
                    },
                ),
            )
            .map_err(|e| anyhow::anyhow!(e))?;
        for _ in 0..10 {
            handle.tick_maintenance().map_err(|e| anyhow::anyhow!(e))?;
            tick_rt(&rt, Duration::from_millis(50));
        }

        // 2. CKB chain reorg rolls back `spend_tx`, restoring `outpoint` as a live funding cell!
        {
            let mut st = mock_chain_state.write().unwrap();
            st.txs.remove(&spend_hash);
        }

        // 3. Peer delivers a sync page with ChannelUpdate + ChannelAnnouncement for the restored
        //    funding cell. `ChannelUpdate` must NOT be dropped using the stale spent cache!
        handle
            .receive_message(
                peer_pk,
                GossipMessage::BroadcastMessagesFilterResult(
                    fnn::fiber::types::BroadcastMessagesFilterResult {
                        messages: vec![
                            BroadcastMessage::ChannelUpdate(cu.clone()),
                            BroadcastMessage::ChannelAnnouncement(ca.clone()),
                        ],
                    },
                ),
            )
            .map_err(|e| anyhow::anyhow!(e))?;
        for _ in 0..15 {
            handle.tick_maintenance().map_err(|e| anyhow::anyhow!(e))?;
            tick_rt(&rt, Duration::from_millis(50));
        }

        let saved_ca = store.get_latest_channel_announcement(&outpoint);
        let saved_cu = store.get_latest_channel_update(&outpoint, true);
        let _ = Cursor::default();
        ensure!(
            saved_ca.is_some() && saved_cu.is_some(),
            "BUG REPRODUCED (Review #10): stale verified_spent_channel_outpoints dropped ChannelUpdate after CKB reorg restored the funding cell (saved_ca={}, saved_cu={})",
            saved_ca.is_some(),
            saved_cu.is_some()
        );
        self.runtime
            .note("Probe GossipReorgSpentFundingCell passed");
        Ok(())
    }

    /// Reviews #5, #6, #7: CCH LND tracker capacity-cliff tests:
    /// - #7: Evicting an active tracker when 101 restored invoices exist must immediately start
    ///   the queued 101st invoice tracker (not stall at 99 active + 1 queued).
    /// - #6: A live creator's `Reserved` slot must NOT be reclaimed on `NotFound` past 15m while
    ///   the creator is still awaiting LND.
    /// - #5: Reconciliation pass at full capacity with slow (600ms) `Open` LND lookups must stay
    ///   bounded under the 1s RPC budget instead of sequentially awaiting all 100 invoices.
    pub(super) fn probe_cch_lnd_capacity_eviction(&mut self) -> Result<()> {
        use fnn::cch::{
            CchTrackingEvent, LndInvoiceStream, LndInvoicesRpcClient, LndPaymentStream,
            LndRouterRpcClient,
        };
        use fnn::simulation::{
            futures_mpsc, lnd_invoicesrpc, lnd_lnrpc, lnd_routerrpc, tonic, CancellationToken,
            InvoiceTrackingReservationResult, LndConnectionInfo, LndTrackerActor, LndTrackerArgs,
            LndTrackerMessage, TaskTracker,
        };
        use ractor::{Actor, OutputPort};
        use std::collections::HashMap;
        use std::sync::{Arc, Mutex};
        use std::time::Duration;

        #[derive(Clone, Default)]
        struct CapacityMockLnd {
            states: Arc<Mutex<HashMap<Hash256, lnd_lnrpc::invoice::InvoiceState>>>,
            lookup_delay: Arc<Mutex<Duration>>,
            subscribed: Arc<Mutex<Vec<Hash256>>>,
            lookup_count: Arc<Mutex<usize>>,
        }

        #[async_trait::async_trait]
        impl LndInvoicesRpcClient for CapacityMockLnd {
            async fn add_hold_invoice(
                &self,
                _req: lnd_invoicesrpc::AddHoldInvoiceRequest,
            ) -> std::result::Result<lnd_invoicesrpc::AddHoldInvoiceResp, tonic::Status>
            {
                Ok(lnd_invoicesrpc::AddHoldInvoiceResp::default())
            }
            async fn settle_invoice(
                &self,
                _req: lnd_invoicesrpc::SettleInvoiceMsg,
            ) -> std::result::Result<lnd_invoicesrpc::SettleInvoiceResp, tonic::Status>
            {
                Ok(lnd_invoicesrpc::SettleInvoiceResp::default())
            }
            async fn cancel_invoice(
                &self,
                _req: lnd_invoicesrpc::CancelInvoiceMsg,
            ) -> std::result::Result<lnd_invoicesrpc::CancelInvoiceResp, tonic::Status>
            {
                Ok(lnd_invoicesrpc::CancelInvoiceResp::default())
            }
            async fn lookup_invoice_v2(
                &self,
                req: lnd_invoicesrpc::LookupInvoiceMsg,
            ) -> std::result::Result<lnd_lnrpc::Invoice, tonic::Status> {
                *self.lookup_count.lock().unwrap() += 1;
                let delay = *self.lookup_delay.lock().unwrap();
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                let hash = match req.invoice_ref {
                    Some(lnd_invoicesrpc::lookup_invoice_msg::InvoiceRef::PaymentHash(bytes))
                        if bytes.len() == 32 =>
                    {
                        Hash256::from(<[u8; 32]>::try_from(bytes).unwrap())
                    }
                    _ => return Err(tonic::Status::invalid_argument("missing hash")),
                };
                match self.states.lock().unwrap().get(&hash).copied() {
                    Some(st) => Ok(lnd_lnrpc::Invoice {
                        state: st as i32,
                        ..Default::default()
                    }),
                    None => Err(tonic::Status::not_found("unable to locate invoice")),
                }
            }
            async fn subscribe_single_invoice(
                &self,
                req: lnd_invoicesrpc::SubscribeSingleInvoiceRequest,
            ) -> std::result::Result<LndInvoiceStream, tonic::Status> {
                if req.r_hash.len() == 32 {
                    let hash = Hash256::from(<[u8; 32]>::try_from(req.r_hash).unwrap());
                    self.subscribed.lock().unwrap().push(hash);
                }
                let (_tx, rx) = futures_mpsc::unbounded();
                Ok(Box::pin(rx))
            }
        }

        #[async_trait::async_trait]
        impl LndRouterRpcClient for CapacityMockLnd {
            async fn send_payment_v2(
                &self,
                _req: lnd_routerrpc::SendPaymentRequest,
            ) -> std::result::Result<LndPaymentStream, tonic::Status> {
                let (_tx, rx) = futures_mpsc::unbounded();
                Ok(Box::pin(rx))
            }
            async fn track_payment_v2(
                &self,
                _req: lnd_routerrpc::TrackPaymentRequest,
            ) -> std::result::Result<LndPaymentStream, tonic::Status> {
                let (_tx, rx) = futures_mpsc::unbounded();
                Ok(Box::pin(rx))
            }
        }

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()?;

        let make_hash = |i: u16| -> Hash256 {
            let mut b = [0u8; 32];
            b[0] = (i >> 8) as u8;
            b[1] = (i & 0xff) as u8;
            Hash256::from(b)
        };

        // --- Part 1 (Review #7): 101 restored invoices -> evict 1 active -> 101st MUST start ---
        {
            let client = Arc::new(CapacityMockLnd::default());
            for i in 1..=101u16 {
                client
                    .states
                    .lock()
                    .unwrap()
                    .insert(make_hash(i), lnd_lnrpc::invoice::InvoiceState::Open);
            }
            // Mark invoice #1 as Canceled so eviction frees its active slot.
            client
                .states
                .lock()
                .unwrap()
                .insert(make_hash(1), lnd_lnrpc::invoice::InvoiceState::Canceled);

            let port = Arc::new(OutputPort::<CchTrackingEvent>::default());
            let (actor, _handle) = rt.block_on(async {
                Actor::spawn(
                    None,
                    LndTrackerActor,
                    LndTrackerArgs {
                        port,
                        lnd_connection: LndConnectionInfo::new(
                            "https://127.0.0.1:10009".parse().unwrap(),
                            None,
                            None,
                        )
                        .with_clients(client.clone(), client.clone()),
                        token: CancellationToken::new(),
                        tracker: TaskTracker::new(),
                    },
                )
                .await
            })?;

            for i in 1..=101u16 {
                let h = make_hash(i);
                actor.send_message(LndTrackerMessage::TrackInvoice(h))?;
            }
            rt.block_on(async {
                tokio::time::sleep(Duration::from_millis(50)).await;
            });
            ensure!(
                !client.subscribed.lock().unwrap().contains(&make_hash(101)),
                "101st restored invoice should initially be queued behind 100 active trackers"
            );

            // Advance virtual Unix clock past the 15-minute unpaid TTL, then trigger eviction.
            self.advance_clock_by(16 * 60 * 1000);
            let _res = rt.block_on(async {
                ractor::call_t!(
                    actor,
                    |reply| LndTrackerMessage::ReserveInvoiceTracking(make_hash(200), reply),
                    5_000
                )
            })?;
            rt.block_on(async {
                tokio::time::sleep(Duration::from_millis(50)).await;
            });
            ensure!(
                client.subscribed.lock().unwrap().contains(&make_hash(101)),
                "BUG REPRODUCED (Review #7): evicting active invoice #1 did NOT drain invoice_queue to start the 101st restored invoice!"
            );
        }

        // --- Part 2 (Review #6): Live creator Reserved slot must NOT be reclaimed on NotFound ---
        {
            let client = Arc::new(CapacityMockLnd::default());
            // Fill 99 restored Open invoices + 1 live creator Reserved invoice (absent in LND -> NotFound).
            for i in 1..=99u16 {
                client
                    .states
                    .lock()
                    .unwrap()
                    .insert(make_hash(i), lnd_lnrpc::invoice::InvoiceState::Open);
            }
            let live_creator_hash = make_hash(100);
            // live_creator_hash is intentionally absent from `client.states` -> returns NotFound!

            let port = Arc::new(OutputPort::<CchTrackingEvent>::default());
            let (actor, _handle) = rt.block_on(async {
                Actor::spawn(
                    None,
                    LndTrackerActor,
                    LndTrackerArgs {
                        port,
                        lnd_connection: LndConnectionInfo::new(
                            "https://127.0.0.1:10009".parse().unwrap(),
                            None,
                            None,
                        )
                        .with_clients(client.clone(), client.clone()),
                        token: CancellationToken::new(),
                        tracker: TaskTracker::new(),
                    },
                )
                .await
            })?;

            for i in 1..=99u16 {
                let h = make_hash(i);
                actor.send_message(LndTrackerMessage::TrackInvoice(h))?;
            }
            let live_res = rt.block_on(async {
                ractor::call_t!(
                    actor,
                    |reply| LndTrackerMessage::ReserveInvoiceTracking(live_creator_hash, reply),
                    5_000
                )
            })?;
            ensure!(live_res == InvoiceTrackingReservationResult::Reserved);

            // Advance past 15-minute TTL while live_creator_hash is still awaiting LND creation.
            self.advance_clock_by(16 * 60 * 1000);
            let thief_res = rt.block_on(async {
                ractor::call_t!(
                    actor,
                    |reply| LndTrackerMessage::ReserveInvoiceTracking(make_hash(201), reply),
                    5_000
                )
            })?;
            ensure!(
                thief_res == InvoiceTrackingReservationResult::CapacityExceeded,
                "BUG REPRODUCED (Review #6): live invoice creator's Reserved slot was reclaimed on NotFound while creator was still awaiting LND (thief_res={thief_res:?})!"
            );
        }

        // --- Part 3 (Review #5): Slow 600ms LND lookups at capacity must stay bounded (< 1s) ---
        {
            let client = Arc::new(CapacityMockLnd::default());
            *client.lookup_delay.lock().unwrap() = Duration::from_millis(600);
            for i in 1..=100u16 {
                client
                    .states
                    .lock()
                    .unwrap()
                    .insert(make_hash(i), lnd_lnrpc::invoice::InvoiceState::Open);
            }

            let port = Arc::new(OutputPort::<CchTrackingEvent>::default());
            let (actor, _handle) = rt.block_on(async {
                Actor::spawn(
                    None,
                    LndTrackerActor,
                    LndTrackerArgs {
                        port,
                        lnd_connection: LndConnectionInfo::new(
                            "https://127.0.0.1:10009".parse().unwrap(),
                            None,
                            None,
                        )
                        .with_clients(client.clone(), client.clone()),
                        token: CancellationToken::new(),
                        tracker: TaskTracker::new(),
                    },
                )
                .await
            })?;

            for i in 1..=100u16 {
                let h = make_hash(i);
                actor.send_message(LndTrackerMessage::TrackInvoice(h))?;
            }
            self.advance_clock_by(16 * 60 * 1000);

            // Must reply within the 1-second receive_btc RPC budget!
            let call_res = rt.block_on(async {
                ractor::call_t!(
                    actor,
                    |reply| LndTrackerMessage::ReserveInvoiceTracking(make_hash(202), reply),
                    1_000
                )
            });
            ensure!(
                call_res.is_ok(),
                "BUG REPRODUCED (Review #5): sequential 600ms LND reconciliation lookups exceeded the 1s RPC deadline and stalled LndTrackerActor mailbox (lookups={})!",
                *client.lookup_count.lock().unwrap()
            );
        }

        self.runtime.note("Probe CchLndCapacityEviction passed");
        Ok(())
    }
}
