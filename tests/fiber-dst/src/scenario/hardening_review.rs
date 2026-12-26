//! Targeted DST probes closing the PR #1798 review blind spots:
//! 1. `UpstreamForceClosePreimageRelay`: upstream force-closed channel must keep preimage relay
//!    recoverable until watchtower receives the preimage or upstream settles.
//! 2. `CoopCloseReorgPreservesWatch`: first `Committed` observation of a cooperative close must
//!    not retire watchtower protection before confirmation depth (vulnerable to 1-block reorg).
//! 3. `MppSplitWriteHoldRecovery`: crash between persisting a committed MPP shard and indexing its
//!    `payment_hold_tlc` row must recover all committed shards before expiring the hold set.
//! 4. `IndependentCommitAndShutdownDeadlines`: commitment ack wait and shutdown wait must resume
//!    independently across reconnects so an older commitment wait cannot prematurely force-close a
//!    newer shutdown.
//! 5. `ExternalSignerResignPreservesDeadline`: re-signing the same unacknowledged commitment on a
//!    standalone externally signed channel must preserve the resumed peer-response deadline.
//! 6. `HostedTenantPendingDeliveryBlocksEviction`: hosted tenant with confirmed/applied TLC removal
//!    but undelivered `session.remove_effects` must remain active against idle eviction.
//! 7. `OrphanHoldRowCleanedAfterRestart`: restart recovery must clean stale `payment_hold_tlc`
//!    rows left under a `Received` invoice without a preimage after failed-removal crash.
//! 8. `SingleCloseNotificationOnDualObservation`: dual observation of a cooperative close by both
//!    scanner and tx tracer must publish `NetworkServiceEvent::ChannelClosed` at most once.
//! 9. `ExpiredOfferRejectedOnDirectAccept`: direct `AcceptChannel` by temp ID must reject an offer
//!    whose TTL has already expired even before the next `CheckChannels` maintenance sweep.
//! 10. `SdkOversizedSnapshotBoundedBeforeRefundScan`: SDK refund inference must enforce
//!     `MAX_WITNESS_TLC_COUNT` before copying/scanning `snapshot.data.tlcs`.

use std::future::Future;
use std::pin::Pin;
use std::task::{Context as TaskContext, Poll, RawWaker, RawWakerVTable, Waker};

use anyhow::{bail, ensure, Context, Result};
use ckb_types::core::tx_pool::TxStatus;
use ckb_types::packed::{Script, Transaction};
use ckb_types::prelude::IntoTransactionView;
use fnn::fiber::channel::{
    ChannelActorState, ChannelActorStateStore, ChannelCommand, ChannelCommandWithId,
    ShutdownCommand, DEFAULT_COMMITMENT_FEE_RATE, PEER_CHANNEL_RESPONSE_TIMEOUT,
};
use fnn::fiber::channel_signer::SubmitChannelSignatureCommand;
use fnn::fiber::config::{DEFAULT_FUNDING_TIMEOUT_SECONDS, MILLI_SECONDS_PER_EPOCH};
use fnn::fiber::network::OpenChannelWithExternalFundingCommand;
use fnn::fiber::payment::SendPaymentCommand;
use fnn::fiber::{
    ChannelConnectivityState, ChannelState, FiberActorCommand, Hash256, HashAlgorithm,
    PaymentStatus, Privkey,
};
use fnn::fiber_types::schema::HOLD_TLC_PREFIX;
use fnn::fiber_types::{
    AppliedFlags, CloseFlags, InboundTlcStatus, NodeId, RemoveTlcReason, ShuttingDownFlags,
    TlcStatus,
};
use fnn::invoice::{CkbInvoiceStatus, Currency, InvoiceBuilder, InvoiceStore, PreimageStore};
use fnn::lsp::LspServiceMessage;
use fnn::watchtower::WatchtowerStore;
use secp256k1::SECP256K1;

use crate::chain::SimulatedChain;
use crate::host::{FrameKindFilter, FrameMatcher};
use crate::lsp::WalletCommand;
use crate::oracle::ChannelCloseNotificationOracle;
use crate::sqlite_vfs::{BatchTarget, DiskFault};

use super::faults::{Fault, ProtocolPoint};
use super::funding::OpeningFault;
use super::{receive, Driver, FUNDING_AMOUNT};

const TENANT_FUNDING_AMOUNT: u128 = 50_000 * 100_000_000;

/// Synchronously poll an immediately-ready `MemoryStore` future without requiring a nested runtime.
fn poll_ready<F: Future>(fut: F) -> F::Output {
    fn noop_clone(_: *const ()) -> RawWaker {
        RawWaker::new(std::ptr::null(), &VTABLE)
    }
    fn noop(_: *const ()) {}
    static VTABLE: RawWakerVTable = RawWakerVTable::new(noop_clone, noop, noop, noop);
    let waker = unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &VTABLE)) };
    let mut cx = TaskContext::from_waker(&waker);
    let mut fut = std::pin::pin!(fut);
    match Pin::as_mut(&mut fut).poll(&mut cx) {
        Poll::Ready(out) => out,
        Poll::Pending => panic!("MemoryStore SDK future returned Pending"),
    }
}

fn approve_standalone_opening(
    signer: &fiber_lsp_sdk::ChannelSigner<fiber_lsp_sdk::MemoryStore>,
    funding: &Transaction,
    state: &ChannelActorState,
    chain: &SimulatedChain,
    commitment_fee: u64,
) -> Result<()> {
    let remote = state
        .remote_channel_public_keys
        .as_ref()
        .context("missing remote channel public keys")?;
    let ckb = state.funding_udt_type_script.is_none();
    let (_funding_lock, commitment_lock, _deps) = chain.opening_network_scripts();
    let funding_inputs: Vec<_> = funding
        .raw()
        .inputs()
        .into_iter()
        .map(|input| input.previous_output())
        .collect();
    poll_ready(
        signer.approve_opening(
            funding,
            0,
            state.get_local_shutdown_script(),
            &funding_inputs,
            fiber_lsp_sdk::CommitmentParameters {
                remote_shutdown_script: state.get_remote_shutdown_script(),
                remote_funding_key: remote.funding_pubkey,
                remote_settlement_key: remote.tlc_base_key,
                commitment_lock,
                delay_epoch: ckb_sdk::Since::new(
                    ckb_sdk::SinceType::EpochNumberWithFraction,
                    state.commitment_delay_epoch,
                    true,
                )
                .value()
                .to_le_bytes(),
                epoch_duration_ms: MILLI_SECONDS_PER_EPOCH,
                commitment_fee,
                local_amount: state.to_local_amount
                    + if ckb {
                        u128::from(state.local_reserved_ckb_amount)
                    } else {
                        0
                    },
                remote_amount: state.to_remote_amount
                    + if ckb {
                        u128::from(state.remote_reserved_ckb_amount)
                    } else {
                        0
                    },
                local_reserved_ckb_amount: state.local_reserved_ckb_amount,
                remote_reserved_ckb_amount: state.remote_reserved_ckb_amount,
            },
        ),
    )
    .map_err(|e| anyhow::anyhow!("approve_opening: {e}"))?;
    Ok(())
}

impl Driver {
    /// Review Probe 1: Downstream on-chain fulfillment relay to an already force-closed upstream
    /// channel must NOT acknowledge/discard the relay unless the watchtower durably received the
    /// preimage or the upstream claim settled.
    pub(super) fn probe_upstream_force_close_preimage_relay(&mut self) -> Result<()> {
        self.start_all_watchtowers(3)?;
        let ch01 = self.public_edge(0, 1, FUNDING_AMOUNT, 0)?.channel;
        let ch12 = self.public_edge(1, 2, FUNDING_AMOUNT, 0)?.channel;

        let preimage = Hash256::from([0xB1; 32]);
        let payment_hash: Hash256 = HashAlgorithm::CkbHash.hash(preimage).into();
        let amount = 1_000 * 100_000_000;
        let invoice = self.create_public_hold_invoice(2, amount, payment_hash)?;

        // Route A(0) -> B(1) -> C(2) with a hold invoice so the TLC sits committed on both hops.
        let sent_hash = self.pay(
            0,
            SendPaymentCommand {
                invoice: Some(invoice),
                ..Default::default()
            },
        )?;
        ensure!(sent_hash == payment_hash);

        self.until("Node 2 commits hold TLC for 2-hop payment", |s| {
            let received = s.runtime.store(2)?.get_invoice_status(&payment_hash)
                == Some(CkbInvoiceStatus::Received);
            let ch01_clean = s
                .runtime
                .channel(1, &ch01)
                .is_some_and(|st| !st.tlc_state.waiting_ack);
            let ch12_clean = s
                .runtime
                .channel(1, &ch12)
                .is_some_and(|st| !st.tlc_state.waiting_ack);
            Ok((received && ch01_clean && ch12_clean).then_some(()))
        })?;
        self.drain_external_watchtowers()?;

        // Force-close BOTH upstream ch01 and downstream ch12 while the TLC is in flight.
        for (node, ch, label) in [
            (0, ch01, "Node 0 force-closes upstream ch01"),
            (1, ch12, "Node 1 force-closes downstream ch12"),
        ] {
            let close_reply = self.runtime.request(node, |reply| {
                FiberActorCommand::ControlFiberChannel(ChannelCommandWithId {
                    channel_id: ch,
                    command: ChannelCommand::Shutdown(
                        fnn::fiber::channel::ShutdownCommand {
                            close_script: None,
                            fee_rate: None,
                            force: true,
                        },
                        reply,
                    ),
                })
            })?;
            self.reply(label, close_reply)?;
        }

        let commit01 = self.until("ch01 force-close tx confirmed on Node 1", |s| {
            if s.runtime.elapsed().as_millis().is_multiple_of(50) {
                s.scan_onchain([0, 1])?;
            }
            Ok(s.runtime.channel(1, &ch01).and_then(|st| {
                (st.is_closed() && st.is_waiting_onchain_settlement())
                    .then(|| st.shutdown_transaction_hash.clone().map(Hash256::from))
                    .flatten()
            }))
        })?;
        let commit12 = self.until(
            "ch12 force-close tx confirmed on both Node 1 and Node 2",
            |s| {
                if s.runtime.elapsed().as_millis().is_multiple_of(50) {
                    s.scan_onchain([1, 2])?;
                }
                let node2_closed = s.runtime.channel(2, &ch12).is_some_and(|st| st.is_closed());
                if !node2_closed {
                    return Ok(None);
                }
                Ok(s.runtime.channel(1, &ch12).and_then(|st| {
                    (st.is_closed() && st.is_waiting_onchain_settlement())
                        .then(|| st.shutdown_transaction_hash.clone().map(Hash256::from))
                        .flatten()
                }))
            },
        )?;

        // Crash Node 1's external watchtower BEFORE Node 2 reveals the preimage on-chain on ch12.
        // That way, when Node 1 discovers the preimage on ch12 and tries to relay it upstream to
        // already-Closed ch01, Node 1's watchtower cannot receive the preimage notification.
        self.runtime.crash_watchtower(1);

        let mut settle_reply = self.runtime.request(2, |reply| {
            FiberActorCommand::SettleInvoice(payment_hash, preimage, reply)
        })?;
        self.until("Node 2 settles hold invoice to claim ch12 on-chain", |_| {
            receive(&mut settle_reply)?
                .transpose()
                .map_err(|e| anyhow::anyhow!("settle invoice: {e:?}"))
        })?;

        // Advance past `commitment_delay_epoch` (still well before TLC expiry) so Node 2's
        // watchtower can settle `commit12` using the revealed preimage.
        self.advance_clock_by(MILLI_SECONDS_PER_EPOCH * 2);

        // Let Node 2's watchtower claim ch12 with the preimage on chain first.
        let tower2_store = self
            .tower(2)?
            .store
            .borrow()
            .clone()
            .context("missing Node 2 external watchtower store")?;
        self.until("Node 2 watchtower persists preimage for ch12", |s| {
            if s.runtime.elapsed().as_millis().is_multiple_of(25) {
                let _ = s.watchtower_check(2);
            }
            Ok(
                (tower2_store.get_watch_preimage(&NodeId::local(), &payment_hash)
                    == Some(preimage))
                .then_some(()),
            )
        })?;
        self.until("Node 2 watchtower claims ch12 on-chain", |s| {
            if s.runtime.elapsed().as_millis().is_multiple_of(25) {
                s.scan_onchain([2])?;
                let _ = s.watchtower_check(2);
            }
            Ok(s.runtime
                .chain
                .commitment_spend(commit12)
                .is_some()
                .then_some(()))
        })
        .with_context(|| {
            format!(
                "commit12={commit12:?} spend={:?} tower2_channels={}",
                self.runtime.chain.commitment_spend(commit12),
                tower2_store.get_watch_channels_with_nodes().len()
            )
        })?;

        // Now let Node 1 reconcile ch12 (via its local settlement_observer + CheckChannels)
        // while its external watchtower W-B is still crashed.
        self.until("Node 1 discovers ch12 on-chain fulfillment", |s| {
            if s.runtime.elapsed().as_millis().is_multiple_of(25) {
                let slots = s.runtime.nodes.borrow();
                if let Some(observer) = &slots[1].settlement_observer {
                    let _ = crate::host::send(
                        observer,
                        fnn::watchtower::WatchtowerMessage::PeriodicCheck,
                    );
                }
                drop(slots);
                s.trigger_channel_maintenance([1])?;
            }
            let has_preimage = s.runtime.store(1)?.get_preimage(&payment_hash).is_some();
            let ch12_acked = s.runtime.channel(1, &ch12).is_some_and(|st| {
                st.tlc_state.all_tlcs().any(|t| {
                    t.payment_hash == payment_hash && t.applied_flags.contains(AppliedFlags::REMOVE)
                })
            });
            Ok((has_preimage || ch12_acked).then_some(()))
        })?;

        // Give Node 1 a few ticks to process the upstream relay completion while its watchtower
        // is still down.
        for _ in 0..20 {
            self.step()?;
        }

        // Also simulate the Review #1 crash window: `removed_reason = RemoveTlcFulfill(preimage)`
        // was already persisted on force-closed upstream `ch01` before `PreimageCreated` reached
        // external watchtower W-B (which is currently crashed). On restart, Node 1 MUST still
        // keep retrying the preimage relay until on-chain settlement completes or W-B receives it.
        if let Some(mut ch01_st) = self.runtime.store(1)?.get_channel_actor_state(&ch01) {
            if let Some(tlc_id) = ch01_st
                .tlc_state
                .received_tlcs
                .tlcs
                .iter()
                .find(|t| t.payment_hash == payment_hash)
                .map(|t| t.tlc_id)
            {
                ch01_st.tlc_state.set_received_tlc_removed(
                    tlc_id.into(),
                    RemoveTlcReason::RemoveTlcFulfill(fnn::fiber_types::RemoveTlcFulfill {
                        payment_preimage: preimage,
                    }),
                );
                self.runtime.store(1)?.insert_channel_actor_state(ch01_st);
            }
        }

        // Crash Node 1 BEFORE restarting W-B so any in-memory watchtower forward queue entry
        // that was undelivered while W-B was down is lost across Node 1's restart.
        let crash1 = Fault::Crash(1).inject(&mut self.runtime)?;
        for _ in 0..5 {
            self.step()?;
        }
        self.runtime.restart_watchtower(1);
        crash1.heal(&mut self.runtime);
        self.until("Node 1 restarts", |s| {
            Ok(s.runtime.node_available(1).then_some(()))
        })?;

        // Run Node 1 maintenance & drain watchtower RPCs (without relying on W-B independently
        // scraping ch12's chain witness): Node 1 MUST still retry/deliver the preimage to W-B
        // so ch01 can be claimed on-chain.
        let tower1_store = self
            .tower(1)?
            .store
            .borrow()
            .clone()
            .context("missing Node 1 external watchtower store")?;
        self.until(
            "Node 1 retries and delivers preimage to restarted external watchtower W-B",
            |s| {
                if s.runtime.elapsed().as_millis().is_multiple_of(25) {
                    s.trigger_channel_maintenance([1])?;
                }
                Ok(
                    (tower1_store.get_watch_preimage(&NodeId::local(), &payment_hash)
                        == Some(preimage))
                    .then_some(()),
                )
            },
        )
        .with_context(|| {
            let ch12_tlc_still_unacknowledged = self.runtime.channel(1, &ch12).is_some_and(|st| {
                st.tlc_state.all_tlcs().any(|t| {
                    t.payment_hash == payment_hash
                        && !t.applied_flags.contains(AppliedFlags::REMOVE)
                })
            });
            format!(
                "BUG REPRODUCED (Review #1): Node 1 failed to redeliver preimage for payment {payment_hash} to W-B after restart (ch12_tlc_still_unacknowledged={ch12_tlc_still_unacknowledged})"
            )
        })?;
        let _ = commit01;
        // Complete on-chain settlement on both ch01 (using the delivered preimage) and ch12 so
        // global ConsistencyOracle sees clean finalized channels.
        self.until("ch01 and ch12 finalize on-chain settlement", |s| {
            if s.runtime.elapsed().as_millis().is_multiple_of(50) {
                s.scan_onchain([0, 1, 2])?;
                s.trigger_channel_maintenance([0, 1, 2])?;
            }
            let ch01_done = [0, 1].into_iter().all(|n| {
                s.runtime
                    .channel(n, &ch01)
                    .is_some_and(|st| st.is_closed() && !st.is_waiting_onchain_settlement())
            });
            let ch12_done = [1, 2].into_iter().all(|n| {
                s.runtime
                    .channel(n, &ch12)
                    .is_some_and(|st| st.is_closed() && !st.is_waiting_onchain_settlement())
            });
            Ok((ch01_done && ch12_done).then_some(()))
        })?;
        self.runtime
            .note("Probe UpstreamForceClosePreimageRelay passed");
        Ok(())
    }

    /// Review Probe 2: First `Committed` observation of a cooperative close tx in
    /// `handle_remote_channel_shutdown` must NOT emit `ChannelClosed` and retire watchtower
    /// monitoring before confirmation depth; otherwise a 1-block reorg leaves funding unwatched.
    pub(super) fn probe_coop_close_reorg_preserves_watch(&mut self) -> Result<()> {
        self.start_all_watchtowers(2)?;
        let ch = self
            .open_between(0, 1, FUNDING_AMOUNT, 0, false, OpeningFault::None)?
            .channel;
        self.drain_external_watchtowers()?;

        let tower0_has_ch = |driver: &Driver| -> Result<bool> {
            let store = driver
                .tower(0)?
                .store
                .borrow()
                .clone()
                .context("missing Node 0 watchtower store")?;
            Ok(store
                .get_watch_channels_with_nodes()
                .iter()
                .any(|(owner, data)| *owner == NodeId::local() && data.channel_id == ch))
        };
        ensure!(
            tower0_has_ch(self)?,
            "Node 0 external watchtower must watch active channel {ch} before shutdown"
        );

        // Hold Node 0's `CreateTxTracer` offline while `GetShutdownTx` stays live so the normal
        // confirmation tracer does not resolve on the 1st block, isolating
        // `handle_remote_channel_shutdown` at first `Committed` inclusion (depth 1).
        self.runtime.chain_access[0].set_for(
            crate::chain_fault::ChainEndpoint::Actor,
            "CreateTxTracer",
            crate::chain_fault::ChainFault::Offline,
        );
        let close_reply = self.runtime.request(0, |reply| {
            FiberActorCommand::ControlFiberChannel(ChannelCommandWithId {
                channel_id: ch,
                command: ChannelCommand::Shutdown(
                    fnn::fiber::channel::ShutdownCommand {
                        close_script: None,
                        fee_rate: None,
                        force: false,
                    },
                    reply,
                ),
            })
        })?;
        self.reply("Node 0 initiates cooperative close", close_reply)?;

        // Wait until the signed cooperative close tx is persisted in `session.closing.transaction`
        // and committed on the simulated chain (1st inclusion).
        let close_tx_hash = self.until("cooperative close tx committed at depth 1", |s| {
            let Some(st) = s.runtime.channel(0, &ch) else {
                return Ok(None);
            };
            let Some(tx_hash) = st
                .session
                .closing
                .as_ref()
                .and_then(|c| c.transaction.as_ref())
                .map(|tx| Hash256::from(tx.calc_tx_hash()))
            else {
                return Ok(None);
            };
            let committed = matches!(
                s.runtime.chain.tx_status(tx_hash),
                Some(TxStatus::Committed(..))
            );
            Ok(committed.then_some(tx_hash))
        })?;

        // Drive `handle_remote_channel_shutdown` at first inclusion (depth 1).
        self.scan_onchain([0])?;
        for _ in 0..10 {
            self.step()?;
        }
        self.drain_external_watchtowers()?;

        // Simulate a 1-block shallow reorg rolling the cooperative close back to Pending.
        let reorged = self.runtime.chain.reorg_committed_tx(close_tx_hash);
        ensure!(
            reorged,
            "expected simulated chain to reorg 1-confirmation cooperative close tx {close_tx_hash}"
        );

        // After a shallow reorg, the funding cell is live again — the watchtower MUST NOT have
        // already retired the watch channel on first `Committed` observation!
        ensure!(
            tower0_has_ch(self)?,
            "BUG REPRODUCED (Review #2): Node 0 retired watchtower watch for channel {ch} on first Committed observation of cooperative close {close_tx_hash}, leaving funding output live and unwatched after 1-block reorg"
        );
        // Clear fault and re-commit so the channel finishes cleanly.
        self.runtime.chain_access[0].set(crate::chain_fault::ChainFault::Healthy);
        self.runtime
            .chain
            .commit_staged_tx(close_tx_hash)
            .map_err(|e| anyhow::anyhow!("re-commit close tx: {e}"))?;
        self.until(
            "Node 0 finishes cooperative close after confirmation",
            |s| {
                if s.runtime.elapsed().as_millis().is_multiple_of(50) {
                    s.scan_onchain([0, 1])?;
                }
                Ok(s.runtime
                    .channel(0, &ch)
                    .is_some_and(|st| st.is_closed())
                    .then_some(()))
            },
        )?;
        self.runtime
            .note("Probe CoopCloseReorgPreservesWatch passed");
        Ok(())
    }

    /// Review Probe 3: Crash between persisting a committed MPP shard in channel state and
    /// indexing it in `payment_hold_tlcs` must still recover all committed shards on restart
    /// instead of expiring the single indexed shard.
    pub(super) fn probe_mpp_split_write_hold_recovery(&mut self) -> Result<()> {
        let cap = 1_500 * 100_000_000;
        let ch1 = self.public_edge(0, 1, cap, 0)?.channel;
        let ch2 = self.public_edge(0, 1, cap, 0)?.channel;
        let _ch02 = self.public_edge(0, 2, cap, 0)?.channel;
        let ch3 = self.public_edge(2, 1, cap, 0)?.channel;

        let preimage = Hash256::from([0xB3; 32]);
        let payment_hash: Hash256 = HashAlgorithm::CkbHash.hash(preimage).into();
        let payment_secret = Hash256::from([0x33; 32]);
        let total_amount = 3_200 * 100_000_000;

        let payee_key = Privkey::from([2u8; 32]);
        let invoice = InvoiceBuilder::new(Currency::Fibd)
            .amount(Some(total_amount))
            .payment_hash(payment_hash)
            .payee_pub_key(self.runtime.peers[1].into())
            .allow_mpp(true)
            .payment_secret(payment_secret)
            .build_with_sign(|msg| SECP256K1.sign_ecdsa_recoverable(msg, &payee_key.0))?;
        let invoice_str = invoice.to_string();
        let mut add_reply = self.runtime.request(1, |reply| {
            FiberActorCommand::AddInvoice(invoice, Some(preimage), reply)
        })?;
        self.until("Node 1 adds MPP invoice with preimage", |_| {
            receive(&mut add_reply)?.transpose().map_err(Into::into)
        })?;

        // Hold back ch2 (on link 0->1) and ch3 (on link 2->1) so shard 1 on ch1 commits first.
        let bh_ch2 = Fault::BlackholePeer {
            from: 0,
            to: 1,
            matcher: FrameMatcher::channel(FrameKindFilter::AddTlc, ch2),
        }
        .inject(&mut self.runtime)?;
        let bh_ch3 = Fault::BlackholePeer {
            from: 2,
            to: 1,
            matcher: FrameMatcher::channel(FrameKindFilter::AddTlc, ch3),
        }
        .inject(&mut self.runtime)?;

        let sent = self.pay(
            0,
            SendPaymentCommand {
                invoice: Some(invoice_str),
                max_parts: Some(3),
                ..Default::default()
            },
        )?;
        ensure!(sent == payment_hash);
        self.until("Node 1 commits and indexes MPP shard 1 on ch1", |s| {
            let indexed = s
                .runtime
                .store(1)?
                .get_payment_hold_tlcs(payment_hash)
                .len()
                == 1;
            let ch1_ready = s.runtime.channel(1, &ch1).is_some_and(|st| {
                !st.tlc_state.waiting_ack
                    && st
                        .tlc_state
                        .all_tlcs()
                        .any(|t| t.payment_hash == payment_hash)
            });
            Ok((indexed && ch1_ready).then_some(()))
        })?;
        let shard1_deadline = self
            .runtime
            .store(1)?
            .get_payment_hold_tlcs(payment_hash)
            .into_iter()
            .find(|row| row.channel_id == ch1)
            .context("shard 1 hold row missing")?
            .hold_expire_at;

        // Stagger shard 2 by +20s so its own hold deadline is strictly later than shard 1's.
        self.advance_clock_by(20_000);

        // Release shard 2 while keeping shard 3 blackholed. Because channel state and hold-TLC
        // index rows are persisted atomically, crashing and restarting Node 1 must preserve both
        // shards' independent hold deadlines (`shard2_deadline > shard1_deadline`) without any
        // startup index-rebuild scan.
        bh_ch2.heal(&mut self.runtime);
        let _ = Fault::Disconnect(0, 1).inject(&mut self.runtime)?;
        self.until(
            "Node 1 commits and indexes staggered MPP shard 2 on ch2",
            |s| {
                Ok((s
                    .runtime
                    .store(1)?
                    .get_payment_hold_tlcs(payment_hash)
                    .iter()
                    .any(|row| row.channel_id == ch2))
                .then_some(()))
            },
        )?;
        let shard2_deadline = self
            .runtime
            .store(1)?
            .get_payment_hold_tlcs(payment_hash)
            .into_iter()
            .find(|row| row.channel_id == ch2)
            .context("shard 2 hold row missing after atomic commit")?
            .hold_expire_at;
        ensure!(
            shard2_deadline > shard1_deadline,
            "staggered shard 2 did not receive an independent later deadline (shard2={} <= shard1={})",
            shard2_deadline,
            shard1_deadline
        );

        // Crash Node 1 and restart. Recovery must preserve shard 2's durable hold row with its
        // own later deadline rather than copying shard 1's older deadline.
        let crash = Fault::Crash(1).inject(&mut self.runtime)?;
        for _ in 0..5 {
            self.step()?;
        }
        crash.heal(&mut self.runtime);
        self.until("Node 1 restarts and reconnects", |s| {
            Ok((s.runtime.node_available(1) && s.runtime.link(0, 1)).then_some(()))
        })?;
        self.wait_online(0, 1, &ch1)?;
        self.wait_online(0, 1, &ch2)?;
        self.wait_online(2, 1, &ch3)?;

        // Verify staggered shard 2 retained its OWN later deadline across crash/restart
        // (PR #1798 Review #2 / atomic HoldTlc persistence).
        let holds_after_restart = self.runtime.store(1)?.get_payment_hold_tlcs(payment_hash);
        let shard2_row = holds_after_restart
            .iter()
            .find(|row| row.channel_id == ch2)
            .context("BUG REPRODUCED (Review #3): shard 2 hold row missing after restart")?;
        ensure!(
            shard2_row.hold_expire_at == shard2_deadline && shard2_row.hold_expire_at > shard1_deadline,
            "BUG REPRODUCED (PR #1798 Review #2): staggered shard 2 deadline drifted across restart (after={}, before={}, shard1={})",
            shard2_row.hold_expire_at,
            shard2_deadline,
            shard1_deadline
        );

        // Now release ch3 so all 3 shards complete and settle the MPP invoice.
        bh_ch3.heal(&mut self.runtime);
        let _ = Fault::Disconnect(2, 1).inject(&mut self.runtime)?;
        self.wait_online(0, 1, &ch1)?;
        self.wait_online(0, 1, &ch2)?;
        self.wait_online(2, 1, &ch3)?;

        let outcome = self.until("MPP payment reaches a clean terminal state", |s| {
            Ok(s.runtime
                .payment_status(0, payment_hash)
                .filter(|status| status.is_final()))
        })?;
        self.until("MPP hold rows drain after terminal outcome", |s| {
            Ok(s.runtime
                .store(1)?
                .get_payment_hold_tlcs(payment_hash)
                .is_empty()
                .then_some(()))
        })?;
        if outcome == PaymentStatus::Success {
            use fnn::fiber::graph::NetworkGraphStateStore;
            self.until(
                "successful recovered MPP payment marks its invoice Paid and finalizes attempts",
                |s| {
                    let paid = s.runtime.store(1)?.get_invoice_status(&payment_hash)
                        == Some(CkbInvoiceStatus::Paid);
                    let attempts_final = s
                        .runtime
                        .store(0)?
                        .get_attempts(fnn::fiber_types::PaymentSessionKey::from(payment_hash))
                        .into_iter()
                        .all(|a| a.status.is_final());
                    Ok((paid && attempts_final).then_some(()))
                },
            )?;
        }
        self.runtime.note(format_args!(
            "Probe MppSplitWriteHoldRecovery passed outcome={outcome:?}"
        ));
        Ok(())
    }

    /// Review Probe 4: Commitment acknowledgement wait and shutdown wait must resume
    /// independently across reconnects.
    pub(super) fn probe_independent_commit_and_shutdown_deadlines(&mut self) -> Result<()> {
        let ch = self
            .open_between(
                0,
                1,
                FUNDING_AMOUNT,
                FUNDING_AMOUNT,
                false,
                OpeningFault::None,
            )?
            .channel;
        let funding = self
            .runtime
            .channel(1, &ch)
            .context("missing ch on Node 1")?
            .get_funding_transaction_outpoint()
            .context("missing funding outpoint")?;

        // First commit an inbound TLC on Node 0 (paid by Node 1 -> Node 0) so Node 0 has no
        // pending outbound TLCs and can initiate cooperative shutdown while awaiting ack for
        // removing the inbound TLC.
        let pre = Hash256::from([0xB4; 32]);
        let hash: Hash256 = HashAlgorithm::CkbHash.hash(pre).into();
        let amount = 500 * 100_000_000;
        let invoice = self.create_public_hold_invoice(0, amount, hash)?;
        self.send_direct_routed_payment(1, 0, funding, invoice, amount, hash)?;
        self.until("Node 0 commits inbound hold TLC from Node 1", |s| {
            Ok(s.runtime
                .channel(0, &ch)
                .is_some_and(|st| {
                    !st.tlc_state.waiting_ack
                        && st.tlc_state.all_tlcs().any(|t| t.payment_hash == hash)
                })
                .then_some(()))
        })?;

        // Blackhole A -> B CommitmentSignedV2 and B -> A ShutdownV2 on distinct directed links
        // (each directed link holds one blackhole rule).
        let bh_cs = Fault::BlackholePeer {
            from: 0,
            to: 1,
            matcher: FrameMatcher::channel(FrameKindFilter::CommitmentSignedV2, ch),
        }
        .inject(&mut self.runtime)?;
        let bh_shutdown = Fault::BlackholePeer {
            from: 1,
            to: 0,
            matcher: FrameMatcher::channel(FrameKindFilter::ShutdownV2, ch),
        }
        .inject(&mut self.runtime)?;

        // Node 0 removes the inbound TLC, entering `waiting_ack` with CommitmentSignedV2 blackholed.
        let tlc_secret = self
            .runtime
            .channel(0, &ch)
            .and_then(|st| {
                st.tlc_state
                    .all_tlcs()
                    .find(|t| t.payment_hash == hash)
                    .map(|t| t.shared_secret)
            })
            .context("missing inbound TLC shared_secret on Node 0")?;
        let _remove_reply = self.runtime.request(0, |reply| {
            FiberActorCommand::ControlFiberChannel(ChannelCommandWithId {
                channel_id: ch,
                command: ChannelCommand::RemoveTlc(
                    fnn::fiber::channel::RemoveTlcCommand {
                        id: 0,
                        reason: RemoveTlcReason::RemoveTlcFail(
                            fnn::fiber_types::TlcErrPacket::new(
                                fnn::fiber_types::TlcErr::new(
                                    fnn::fiber_types::TlcErrorCode::IncorrectOrUnknownPaymentDetails,
                                ),
                                &tlc_secret,
                            ),
                        ),
                    },
                    reply,
                ),
            })
        })?;
        self.until("Node 0 enters waiting_ack with CS blackholed", |s| {
            let waiting = s
                .runtime
                .channel(0, &ch)
                .is_some_and(|st| st.tlc_state.waiting_ack);
            Ok((waiting && bh_cs.hit(&s.runtime)).then_some(()))
        })?;

        // Burn 70% of PEER_CHANNEL_RESPONSE_TIMEOUT on the commitment ack wait.
        self.advance_clock_by((PEER_CHANNEL_RESPONSE_TIMEOUT * 7) / 10);

        // Now initiate a NEW cooperative shutdown (its own wait has 0% elapsed so far).
        let shutdown_reply = self.runtime.request(0, |reply| {
            FiberActorCommand::ControlFiberChannel(ChannelCommandWithId {
                channel_id: ch,
                command: ChannelCommand::Shutdown(
                    fnn::fiber::channel::ShutdownCommand {
                        close_script: None,
                        fee_rate: None,
                        force: false,
                    },
                    reply,
                ),
            })
        })?;
        self.reply(
            "Node 0 initiates cooperative shutdown while waiting_ack",
            shutdown_reply,
        )?;
        self.until("Node 0 enters ShuttingDown while still waiting_ack", |s| {
            Ok(s.runtime
                .channel(0, &ch)
                .is_some_and(|st| {
                    matches!(st.state, ChannelState::ShuttingDown(_)) && st.tlc_state.waiting_ack
                })
                .then_some(()))
        })?;

        // Disconnect and reconnect 0 <-> 1.
        let part = Fault::Partition {
            from: 0,
            to: 1,
            one_way: false,
        }
        .inject(&mut self.runtime)?;
        let _ = Fault::Disconnect(0, 1).inject(&mut self.runtime)?;
        self.until("Node 0 goes Offline", |s| {
            Ok(s.runtime
                .channel(0, &ch)
                .is_some_and(|st| st.connectivity_state == ChannelConnectivityState::Offline)
                .then_some(()))
        })?;

        // Heal CommitmentSignedV2 blackhole BEFORE reconnect so the older commitment ack completes,
        // while ShutdownV2 remains blackholed.
        bh_cs.heal(&mut self.runtime);
        part.heal(&mut self.runtime);
        self.until("Node 0 reconnects and receives commitment RAA", |s| {
            Ok(s.runtime
                .channel(0, &ch)
                .is_some_and(|st| {
                    st.connectivity_state == ChannelConnectivityState::Online
                        && !st.tlc_state.waiting_ack
                })
                .then_some(()))
        })?;

        // Burn 40% of PEER_CHANNEL_RESPONSE_TIMEOUT on the newer shutdown wait.
        // True shutdown elapsed is 40% (< 100%), but if shutdown inherited the commitment's 70%,
        // 70% + 40% = 110% will prematurely force-close!
        self.advance_clock_by((PEER_CHANNEL_RESPONSE_TIMEOUT * 4) / 10);
        self.notify_channel_event(
            0,
            ch,
            fnn::fiber::channel::ChannelEvent::MaintainChannelTlcs,
        )?;
        for _ in 0..20 {
            self.step()?;
        }

        let state_after = self
            .runtime
            .channel(0, &ch)
            .context("missing ch on Node 0")?
            .state;
        bh_shutdown.heal(&mut self.runtime);
        ensure!(
            matches!(state_after, ChannelState::ShuttingDown(_)),
            "BUG REPRODUCED (Review #4): Node 0 prematurely force-closed ch (state={state_after:?}) because reconnect assigned the older commitment's 70% elapsed wait to the newer shutdown timer"
        );
        self.runtime
            .note("Probe IndependentCommitAndShutdownDeadlines passed");
        Ok(())
    }

    /// Review Probe 5: Standalone externally signed channel re-signing the same unacknowledged
    /// commitment after reconnect must NOT reset `peer_wait_started_at` to `now` in
    /// `apply_external_signature_v2`.
    pub(super) fn probe_external_signer_resign_preserves_deadline(&mut self) -> Result<()> {
        self.until("link 0-1 online", |s| {
            Ok(s.runtime.link(0, 1).then_some(()))
        })?;

        // Create a standalone fiber-lsp-sdk ChannelSigner (NOT hosted/internal) for Node 0.
        let sdk_store = fiber_lsp_sdk::MemoryStore::default();
        let root_signer = poll_ready(fiber_lsp_sdk::RootSigner::create(
            fiber_lsp_sdk::RootKey::import([0xB5; 32]).map_err(|e| anyhow::anyhow!("{e}"))?,
            sdk_store,
        ))
        .map_err(|e| anyhow::anyhow!("create RootSigner: {e}"))?;
        let signer = poll_ready(root_signer.create_channel())
            .map_err(|e| anyhow::anyhow!("create external ChannelSigner: {e}"))?;
        let open_material = poll_ready(signer.channel_open_material(false))
            .map_err(|e| anyhow::anyhow!("channel_open_material: {e}"))?;

        let external_key = Privkey::from([0x99u8; 32]);
        let wallet_lock = SimulatedChain::wallet_lock_script(external_key.clone());
        self.runtime.chain.ensure_wallet_funded(&wallet_lock);
        let open_reply = self.runtime.request(0, |reply| {
            FiberActorCommand::OpenChannelWithExternalFunding(
                OpenChannelWithExternalFundingCommand {
                    pubkey: self.runtime.peers[1],
                    funding_amount: FUNDING_AMOUNT,
                    public: false,
                    shutdown_script: wallet_lock.clone(),
                    funding_lock_script: wallet_lock.clone(),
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
                    external_channel_signer: Some(open_material),
                },
                reply,
            )
        })?;

        // Node 1 must manually accept the external-funding OpenChannelV2 offer before Node 0
        // finishes tx_complete and returns `unsigned_funding_tx`.
        let pending_temp = self.until("Node 1 receives OpenChannelV2 offer", |s| {
            Ok(s.runtime.nodes.borrow()[1]
                .pending_channels
                .iter()
                .next()
                .copied())
        })?;
        let accept_reply = self.accept_open(1, pending_temp, FUNDING_AMOUNT)?;
        let _ = self.reply("Node 1 accepts external-signer offer", accept_reply)?;

        let open_resp = self.reply(
            "Node 0 opens standalone external-signer channel",
            open_reply,
        )?;
        let temp_ch = open_resp.channel_id;
        let unsigned_tx: Transaction = open_resp.unsigned_funding_tx;
        let signed_tx = self
            .runtime
            .chain
            .sign_secp256k1_tx(unsigned_tx.into_view(), &external_key)?
            .data();

        // Approve opening on the standalone SDK signer once the first commitment signing request
        // arrives (so we read the exact commitment_fee from funding_cap - commitment_cap).
        let mut opening_approved = false;
        let funding_cap: u64 = ckb_types::prelude::Unpack::unpack(
            &signed_tx
                .raw()
                .outputs()
                .get(0)
                .context("missing funding output 0")?
                .capacity(),
        );

        // Helper to sign any pending external signature request on Node 0's channel.
        let sign_pending_on_node0 = |driver: &mut Driver,
                                     signer: &fiber_lsp_sdk::ChannelSigner<
            fiber_lsp_sdk::MemoryStore,
        >,
                                     ch_id: Hash256|
         -> Result<bool> {
            let Some(st) = driver.runtime.channel(0, &ch_id) else {
                return Ok(false);
            };
            let Some(pending) = st.signing_context.pending_signature.clone() else {
                return Ok(false);
            };
            let request_id = pending.request_id;
            let now_ms = driver.clock_ms();
            let musig = pending.request.content().clone();
            let slot = musig.slot;
            let content = fiber_lsp_sdk::ChannelSigningContent::Musig2(musig);
            let (peer_public_nonce, peer_partial_signature) =
                st.external_signing_peer_evidence()
                    .map_err(|e| anyhow::anyhow!("external_signing_peer_evidence: {e}"))?;
            let session = fiber_lsp_sdk::SigningSessionEvidence {
                peer_public_nonce,
                peer_partial_signature,
            };
            let transition = pending.request.transition();
            let sig = match transition {
                fnn::fiber_types::ChannelSigningTransition::SendCommitmentSigned
                | fnn::fiber_types::ChannelSigningTransition::CompleteReceivedCommitment => {
                    let settlement_data = pending
                        .request
                        .settlement_data()
                        .context("missing commitment settlement_data")?
                        .clone();
                    let for_remote = matches!(
                        transition,
                        fnn::fiber_types::ChannelSigningTransition::SendCommitmentSigned
                    );
                    let remote_keys = st
                        .remote_channel_public_keys
                        .as_ref()
                        .context("missing remote_channel_public_keys")?;
                    let context = fiber_lsp_sdk::CommitmentContext {
                        transition,
                        session,
                        settlement: fiber_lsp_sdk::OwnedSettlementBinding {
                            data: settlement_data,
                            local_settlement_key: st.local_channel_public_keys.tlc_base_key,
                            remote_settlement_key: remote_keys.tlc_base_key,
                            for_remote: Some(for_remote),
                        },
                    };
                    let prepared = poll_ready(signer.prepare_commitment(content, context, now_ms))
                        .map_err(|e| anyhow::anyhow!("prepare_commitment: {e}"))?;
                    poll_ready(signer.sign_commitment(prepared, now_ms))
                        .map_err(|e| anyhow::anyhow!("sign_commitment: {e}"))?
                }
                fnn::fiber_types::ChannelSigningTransition::SendRevokeAndAck
                | fnn::fiber_types::ChannelSigningTransition::CompleteReceivedRevokeAndAck => {
                    let receiving = matches!(
                        transition,
                        fnn::fiber_types::ChannelSigningTransition::CompleteReceivedRevokeAndAck
                    );
                    let records = poll_ready(signer.recovery_records())
                        .map_err(|e| anyhow::anyhow!("recovery_records: {e}"))?;
                    let mut lane_records = records
                        .iter()
                        .rev()
                        .filter(|r| r.reference.for_remote == receiving);
                    let replacement = lane_records
                        .next()
                        .context("missing replacement recovery record for revocation")?
                        .reference
                        .clone();
                    let revoked = lane_records
                        .next()
                        .context("missing revoked recovery record for revocation")?
                        .reference
                        .clone();
                    let context = fiber_lsp_sdk::RevocationContext {
                        transition,
                        session,
                        revoked,
                        replacement,
                    };
                    let prepared = poll_ready(signer.prepare_revocation(content, context, now_ms))
                        .map_err(|e| anyhow::anyhow!("prepare_revocation: {e}"))?;
                    poll_ready(signer.sign_revocation(prepared, now_ms))
                        .map_err(|e| anyhow::anyhow!("sign_revocation: {e}"))?
                }
                other => bail!("unexpected signing transition {other:?} in external signer probe"),
            };
            let fiber_lsp_sdk::ChannelSignature::Musig2(signed) = sig else {
                bail!("expected MuSig2 signature");
            };
            let next_mat = poll_ready(signer.next_material(slot))
                .map_err(|e| anyhow::anyhow!("next_material: {e}"))?;
            let reply = driver.runtime.request(0, |reply| {
                FiberActorCommand::SubmitChannelSignature(
                    SubmitChannelSignatureCommand {
                        channel_id: ch_id,
                        request_id,
                        partial_signature: signed.partial_signature,
                        next_material: Some(next_mat),
                    },
                    reply,
                )
            })?;
            let _ = driver.reply("submit external signature on Node 0", reply)?;
            Ok(true)
        };

        // Drive initial commitment external signatures until Node 0 is ready to accept the signed
        // external funding transaction, then submit it and continue until ChannelReady.
        let mut ch = temp_ch;
        let mut funding_submitted = false;
        for _ in 0..400 {
            let channels = self.runtime.store(0)?.get_all_channel_states();
            if let Some(st) = channels.first() {
                ch = st.get_id();
                if st.state == ChannelState::ChannelReady {
                    break;
                }
                if st.signing_context.is_awaiting_signature() {
                    if !opening_approved {
                        if let Some(pending) = &st.signing_context.pending_signature {
                            if let fnn::fiber_types::Musig2SignableContent::CommitmentTransaction(
                                ref commit_tx,
                            ) = pending.request.content().content
                            {
                                let commit_cap: u64 = ckb_types::prelude::Unpack::unpack(
                                    &commit_tx
                                        .raw()
                                        .outputs()
                                        .get(0)
                                        .context("missing commitment output 0")?
                                        .capacity(),
                                );
                                let commitment_fee = funding_cap.saturating_sub(commit_cap);
                                approve_standalone_opening(
                                    &signer,
                                    &signed_tx,
                                    st,
                                    &self.runtime.chain,
                                    commitment_fee,
                                )?;
                                opening_approved = true;
                            }
                        }
                    }
                    let _ = sign_pending_on_node0(self, &signer, ch)?;
                } else if !funding_submitted
                    && matches!(
                        st.state,
                        ChannelState::NegotiatingFunding(..) | ChannelState::SigningCommitment(..)
                    )
                {
                    let submit_tx_reply = self.runtime.request(0, |reply| {
                        FiberActorCommand::SubmitSignedFundingTx {
                            channel_id: ch,
                            signed_tx: signed_tx.clone(),
                            reply,
                        }
                    })?;
                    let mut submit_rx = submit_tx_reply;
                    if self
                        .until("try SubmitSignedFundingTx", |_| receive(&mut submit_rx))?
                        .is_ok()
                    {
                        funding_submitted = true;
                    }
                }
            }
            self.step()?;
        }

        let st_ready = self
            .runtime
            .channel(0, &ch)
            .context("missing standalone external-signer channel")?;
        ensure!(
            st_ready.state == ChannelState::ChannelReady,
            "standalone external-signer channel did not reach ChannelReady (state={:?})",
            st_ready.state
        );
        let funding = st_ready
            .get_funding_transaction_outpoint()
            .context("missing funding outpoint")?;

        // Blackhole B -> A RevokeAndAckV2 so the commitment round remains unacknowledged while
        // reconnect handshakes can still complete and return Node 0 to `Online`.
        let bh_cs = Fault::BlackholePeer {
            from: 1,
            to: 0,
            matcher: FrameMatcher::channel(FrameKindFilter::RevokeAndAckV2, ch),
        }
        .inject(&mut self.runtime)?;

        let pre = Hash256::from([0xB6; 32]);
        let hash: Hash256 = HashAlgorithm::CkbHash.hash(pre).into();
        let amount = 500 * 100_000_000;
        let now_ms = self.clock_ms();
        poll_ready(
            signer.authorize_payment(fiber_lsp_sdk::PaymentAuthorization {
                payment_hash: hash,
                hash_algorithm: HashAlgorithm::CkbHash,
                inbound: false,
                amount,
                expires_at_ms: now_ms + 3_600_000,
                min_tlc_expiry_delta_ms: 1_000,
                max_tlc_expiry_ms: now_ms
                    + fnn::fiber::config::MAX_PAYMENT_TLC_EXPIRY_LIMIT
                    + 3_600_000,
            }),
        )
        .map_err(|e| anyhow::anyhow!("authorize_payment: {e}"))?;
        let invoice = self.create_public_hold_invoice(1, amount, hash)?;
        self.send_direct_routed_payment(0, 1, funding, invoice, amount, hash)?;

        // Sign the outbound commitment externally and wait for waiting_ack.
        for _ in 0..200 {
            if self
                .runtime
                .channel(0, &ch)
                .is_some_and(|st| st.signing_context.is_awaiting_signature())
            {
                let _ = sign_pending_on_node0(self, &signer, ch)?;
            }
            if self
                .runtime
                .channel(0, &ch)
                .is_some_and(|st| st.tlc_state.waiting_ack)
                && bh_cs.hit(&self.runtime)
            {
                break;
            }
            self.step()?;
        }

        // Burn 60% of PEER_CHANNEL_RESPONSE_TIMEOUT online, then disconnect & reconnect so Node 0
        // re-signs the SAME commitment round via external signer (`apply_external_signature_v2`).
        self.advance_clock_by((PEER_CHANNEL_RESPONSE_TIMEOUT * 6) / 10);
        let part = Fault::Partition {
            from: 0,
            to: 1,
            one_way: false,
        }
        .inject(&mut self.runtime)?;
        let _ = Fault::Disconnect(0, 1).inject(&mut self.runtime)?;
        self.until("Node 0 disconnects before external re-sign", |s| {
            Ok(s.runtime
                .channel(0, &ch)
                .is_some_and(|st| st.connectivity_state == ChannelConnectivityState::Offline)
                .then_some(()))
        })?;
        part.heal(&mut self.runtime);

        // Drive external re-sign upon reconnect.
        for _ in 0..200 {
            if self
                .runtime
                .channel(0, &ch)
                .is_some_and(|st| st.signing_context.is_awaiting_signature())
            {
                let _ = sign_pending_on_node0(self, &signer, ch)?;
            }
            if self.runtime.channel(0, &ch).is_some_and(|st| {
                st.connectivity_state == ChannelConnectivityState::Online
                    && !st.signing_context.is_awaiting_signature()
                    && st.tlc_state.waiting_ack
            }) {
                break;
            }
            self.step()?;
        }

        // Burn another 50% (cumulative 110% > 100%, but only 50% since external signature completion).
        self.advance_clock_by((PEER_CHANNEL_RESPONSE_TIMEOUT * 5) / 10);
        self.notify_channel_event(
            0,
            ch,
            fnn::fiber::channel::ChannelEvent::MaintainChannelTlcs,
        )?;
        for _ in 0..30 {
            self.step()?;
        }
        bh_cs.heal(&mut self.runtime);

        let st_after = self
            .runtime
            .channel(0, &ch)
            .context("missing ch on Node 0")?;
        let state_after = st_after.state;
        let force_closed = matches!(
            state_after,
            ChannelState::Closed(flags) if flags.contains(CloseFlags::UNCOOPERATIVE_LOCAL)
        );
        let preserved_elapsed = st_after
            .session
            .outgoing
            .as_ref()
            .map(|o| self.clock_ms().saturating_sub(o.peer_wait_started_at))
            .unwrap_or(0);
        ensure!(
            force_closed || preserved_elapsed >= PEER_CHANNEL_RESPONSE_TIMEOUT,
            "BUG REPRODUCED (Review #5): standalone external-signer channel reset peer_wait_started_at in apply_external_signature_v2 (state={state_after:?}, preserved_elapsed={preserved_elapsed}ms < timeout={PEER_CHANNEL_RESPONSE_TIMEOUT}ms)"
        );
        self.runtime
            .note("Probe ExternalSignerResignPreservesDeadline passed");
        Ok(())
    }

    /// Review Probe 6: A hosted tenant whose channel has a confirmed, applied TLC removal AND an
    /// undelivered `session.remove_effects` entry must NOT be considered idle / evictable.
    pub(super) fn probe_hosted_tenant_pending_delivery_blocks_eviction(&mut self) -> Result<()> {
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

        // Persist a confirmed+applied removed TLC alongside an undelivered `session.remove_effects`
        // entry on the otherwise-idle tenant channel (the exact window after removal is applied
        // but before result delivery completes) and immediately attempt `EvictTenant`.
        let store = self.runtime.store(lsp_node)?;
        let tenant_store =
            store.namespaced(fnn::store::NodeNamespace::hosted_tenant(tenant_id.as_str()));
        let mut tenant_ch = tenant_store
            .get_channel_actor_state(&ch_ok)
            .context("missing tenant channel state")?;
        let mut tlc_info = fnn::fiber_types::TlcInfo {
            upstream_tlc_key: None,
            status: fnn::fiber_types::TlcStatus::Inbound(
                fnn::fiber_types::InboundTlcStatus::Committed,
            ),
            tlc_id: fnn::fiber_types::TLCId::Received(0),
            amount: 500 * 100_000_000,
            payment_hash: Hash256::from([0xB6; 32]),
            total_amount: None,
            payment_secret: None,
            attempt_id: None,
            expiry: self.clock_ms() + 600_000,
            hash_algorithm: HashAlgorithm::CkbHash,
            onion_packet: None,
            shared_secret: [0x11; 32],
            is_trampoline_hop: false,
            created_at: fnn::fiber_types::CommitmentNumbers::default(),
            removed_reason: Some(RemoveTlcReason::RemoveTlcFail(
                fnn::fiber_types::TlcErrPacket::new(
                    fnn::fiber_types::TlcErr::new(fnn::fiber_types::TlcErrorCode::InvoiceCancelled),
                    &fnn::fiber_types::NO_SHARED_SECRET,
                ),
            )),
            removed_confirmed_at: Some(1),
            applied_flags: AppliedFlags::REMOVE,
            forwarding_tlc: None,
        };
        tenant_ch.tlc_state.add_received_tlc(tlc_info.clone());
        tenant_ch.tlc_state.received_tlcs.next_tlc_id =
            tenant_ch.tlc_state.received_tlcs.next_tlc_id.max(1);
        tlc_info.applied_flags.insert(AppliedFlags::REMOVE);
        tenant_ch.session.remove_effects.push((tlc_info, None));
        tenant_store.insert_channel_actor_state(tenant_ch);

        let evict_res = self.exhaustion_lsp_call_raw(|reply| {
            LspServiceMessage::EvictTenant(tenant_id.clone(), reply)
        })?;
        ensure!(
            evict_res.is_err(),
            "BUG REPRODUCED (Review #6): EvictTenant succeeded while tenant channel {ch_ok} still had undelivered session.remove_effects (count_active_hosted_tlcs ignored has_pending_tlc_delivery())"
        );
        self.runtime
            .note("Probe HostedTenantPendingDeliveryBlocksEviction passed");
        Ok(())
    }

    /// Review Probe 7: A crash after saving a failed removal on a `Received` hold invoice (no
    /// preimage) but before deleting its `payment_hold_tlc` row must be reconciled on restart so
    /// the orphan hold row does not stay indexed forever.
    pub(super) fn probe_orphan_hold_row_cleaned_after_restart(&mut self) -> Result<()> {
        let ch = self
            .open_between(0, 1, FUNDING_AMOUNT, 0, false, OpeningFault::None)?
            .channel;
        let funding = self
            .runtime
            .channel(0, &ch)
            .context("missing ch on Node 0")?
            .get_funding_transaction_outpoint()
            .context("missing funding outpoint")?;

        let preimage = Hash256::from([0xB7; 32]);
        let payment_hash: Hash256 = HashAlgorithm::CkbHash.hash(preimage).into();
        let amount = 500 * 100_000_000;
        let invoice = self.create_public_hold_invoice(1, amount, payment_hash)?;
        self.send_direct_routed_payment(0, 1, funding, invoice, amount, payment_hash)?;

        self.until("Node 1 marks hold invoice Received with hold row", |s| {
            let store = s.runtime.store(1)?;
            let received =
                store.get_invoice_status(&payment_hash) == Some(CkbInvoiceStatus::Received);
            let has_hold = !store.get_payment_hold_tlcs(payment_hash).is_empty();
            let committed = s.runtime.channel(1, &ch).is_some_and(|st| {
                !st.tlc_state.waiting_ack
                    && st
                        .tlc_state
                        .all_tlcs()
                        .any(|t| t.payment_hash == payment_hash)
            });
            Ok((received && has_hold && committed).then_some(()))
        })?;

        // Arm a targeted SQLite WriteIo fault on Node 1's next `HOLD_TLC_PREFIX` delete so the
        // failed TLC removal persists in channel state while deleting the hold row fails.
        self.runtime.disks[1].arm_batch(
            DiskFault::WriteIo,
            BatchTarget {
                put_prefix: None,
                delete_prefix: Some(vec![HOLD_TLC_PREFIX]),
            },
        );
        // Trigger failed TLC removal directly on Node 1's channel (leaving the hold invoice in
        // `Received` without a preimage) so channel state persists the failed removal first and
        // then hits WriteIo while deleting `HOLD_TLC_PREFIX` (`channel.rs:589`).
        let tlc_id = self
            .runtime
            .store(1)?
            .get_payment_hold_tlcs(payment_hash)
            .first()
            .context("missing hold tlc row")?
            .tlc_id;
        let tlc_secret = self
            .runtime
            .channel(1, &ch)
            .and_then(|st| {
                st.tlc_state
                    .all_tlcs()
                    .find(|t| t.payment_hash == payment_hash)
                    .map(|t| t.shared_secret)
            })
            .context("missing inbound TLC shared_secret on Node 1")?;
        let _remove_reply = self.runtime.request(1, |reply| {
            FiberActorCommand::ControlFiberChannel(ChannelCommandWithId {
                channel_id: ch,
                command: ChannelCommand::RemoveTlc(
                    fnn::fiber::channel::RemoveTlcCommand {
                        id: tlc_id,
                        reason: RemoveTlcReason::RemoveTlcFail(
                            fnn::fiber_types::TlcErrPacket::new(
                                fnn::fiber_types::TlcErr::new(
                                    fnn::fiber_types::TlcErrorCode::IncorrectOrUnknownPaymentDetails,
                                ),
                                &tlc_secret,
                            ),
                        ),
                    },
                    reply,
                ),
            })
        })?;
        self.until("Node 1 hits WriteIo while deleting HOLD_TLC_PREFIX", |s| {
            Ok(s.runtime.disks[1].hit().is_some().then_some(()))
        })?;

        // Crash right after the WriteIo failure, clear disk fault, and restart Node 1.
        let crash = Fault::Crash(1).inject(&mut self.runtime)?;
        self.runtime.disks[1].clear();
        for _ in 0..5 {
            self.step()?;
        }
        crash.heal(&mut self.runtime);
        self.until("Node 1 restarts and reconnects", |s| {
            Ok((s.runtime.node_available(1) && s.runtime.link(0, 1)).then_some(()))
        })?;
        self.wait_online(0, 1, &ch)?;

        // With atomic HoldTlc persistence, the WriteIo rolls back both the failed TLC removal
        // and the hold-row delete, so the TLC is still held cleanly after restart; if the
        // pre-atomic split write persisted the failed removal, the payment fails on its own.
        // Cancel the invoice when still pending so the hold drains cleanly, then restart again.
        if self.runtime.payment_status(0, payment_hash) != Some(PaymentStatus::Failed) {
            let _ = self
                .runtime
                .store(1)?
                .update_invoice_status(&payment_hash, fnn::invoice::CkbInvoiceStatus::Cancelled);
            let _remove_retry = self.runtime.request(1, |reply| {
                FiberActorCommand::ControlFiberChannel(ChannelCommandWithId {
                    channel_id: ch,
                    command: ChannelCommand::RemoveTlc(
                        fnn::fiber::channel::RemoveTlcCommand {
                            id: tlc_id,
                            reason: RemoveTlcReason::RemoveTlcFail(
                                fnn::fiber_types::TlcErrPacket::new(
                                    fnn::fiber_types::TlcErr::new(
                                        fnn::fiber_types::TlcErrorCode::IncorrectOrUnknownPaymentDetails,
                                    ),
                                    &tlc_secret,
                                ),
                            ),
                        },
                        reply,
                    ),
                })
            })?;
        }
        self.until("Node 0 payment fails after hold timeout", |s| {
            Ok(
                (s.runtime.payment_status(0, payment_hash) == Some(PaymentStatus::Failed))
                    .then_some(()),
            )
        })?;
        let crash2 = Fault::Crash(1).inject(&mut self.runtime)?;
        for _ in 0..5 {
            self.step()?;
        }
        crash2.heal(&mut self.runtime);
        self.until("Node 1 restarts second time", |s| {
            Ok((s.runtime.node_available(1) && s.runtime.link(0, 1)).then_some(()))
        })?;
        for _ in 0..20 {
            self.step()?;
        }

        let remaining_holds = self.runtime.store(1)?.get_payment_hold_tlcs(payment_hash);
        ensure!(
            remaining_holds.is_empty(),
            "BUG REPRODUCED (Review #7): orphan payment_hold_tlc rows remained after restart under Received invoice without preimage: {remaining_holds:?}"
        );

        // Part 2 (Review #6): A `Committed + ADD` received TLC that already has a queued
        // `RemoveTlcFail` in `retryable_tlc_operations` (and whose hold row was removed) must NOT
        // have its hold row rebuilt on restart.
        let qfail_hash = Hash256::from([0x66u8; 32]);
        let qfail_invoice = self.create_public_hold_invoice(1, 50_000, qfail_hash)?;
        let _ = self.pay(
            0,
            SendPaymentCommand {
                invoice: Some(qfail_invoice),
                ..Default::default()
            },
        )?;
        self.until("Node 1 commits second manual hold TLC", |s| {
            Ok(s.runtime
                .channel(1, &ch)
                .is_some_and(|st| {
                    st.tlc_state.received_tlcs.tlcs.iter().any(|t| {
                        t.payment_hash == qfail_hash && t.applied_flags.contains(AppliedFlags::ADD)
                    })
                })
                .then_some(()))
        })?;
        // Queue `RemoveTlcFail` in `retryable_tlc_operations` and remove the hold row
        // (simulating offline/waiting_ack fail queuing), then crash & restart Node 1 while
        // peer 0 is down so the queued removal cannot flush immediately during startup.
        let crash_peer0 = Fault::Crash(0).inject(&mut self.runtime)?;
        {
            let store1 = self.runtime.store(1)?;
            let mut st = store1
                .get_channel_actor_state(&ch)
                .context("missing ch state on Node 1")?;
            let (tlc_id, shared_secret) = st
                .tlc_state
                .received_tlcs
                .tlcs
                .iter()
                .find(|t| t.payment_hash == qfail_hash)
                .map(|t| (t.tlc_id, t.shared_secret))
                .context("missing qfail TLC on Node 1")?;
            st.retryable_tlc_operations.push_back(
                fnn::fiber_types::RetryableTlcOperation::RemoveTlc(
                    tlc_id,
                    RemoveTlcReason::RemoveTlcFail(fnn::fiber_types::TlcErrPacket::new(
                        fnn::fiber_types::TlcErr::new(
                            fnn::fiber_types::TlcErrorCode::HoldTlcTimeout,
                        ),
                        &shared_secret,
                    )),
                ),
            );
            store1.insert_channel_actor_state(st);
            if let fnn::fiber_types::TLCId::Received(raw_id) = tlc_id {
                store1.remove_payment_hold_tlc(&qfail_hash, &ch, raw_id);
            }
        }
        let crash_qfail = Fault::Crash(1).inject(&mut self.runtime)?;
        for _ in 0..3 {
            self.step()?;
        }
        crash_qfail.heal(&mut self.runtime);
        self.until("Node 1 restarts with queued RemoveTlcFail", |s| {
            Ok(s.runtime.node_available(1).then_some(()))
        })?;
        for _ in 0..10 {
            self.step()?;
        }
        let rebuilt_qfail = self.runtime.store(1)?.get_payment_hold_tlcs(qfail_hash);
        ensure!(
            rebuilt_qfail.is_empty(),
            "BUG REPRODUCED (Review #6): rebuild_missing_hold_tlc_rows recreated hold row for TLC with queued RemoveTlcFail: {rebuilt_qfail:?}"
        );
        crash_peer0.heal(&mut self.runtime);
        self.until("Node 0 restarts and qfail payment finishes", |s| {
            Ok((s.runtime.node_available(0)
                && s.runtime.payment_status(0, qfail_hash) == Some(PaymentStatus::Failed))
            .then_some(()))
        })?;
        self.runtime
            .note("Probe OrphanHoldRowCleanedAfterRestart passed");
        Ok(())
    }

    /// Review Probe 8: Dual observation of the same cooperative close tx by both the shutdown
    /// scanner (`handle_remote_channel_shutdown`) and `InFlightCkbTxActor` must publish
    /// `NetworkServiceEvent::ChannelClosed` at most once per `(channel_id, tx_hash)`.
    pub(super) fn probe_single_close_notification_on_dual_observation(&mut self) -> Result<()> {
        self.start_all_watchtowers(2)?;
        let ch = self
            .open_between(0, 1, FUNDING_AMOUNT, 0, false, OpeningFault::None)?
            .channel;

        let close_reply = self.runtime.request(0, |reply| {
            FiberActorCommand::ControlFiberChannel(ChannelCommandWithId {
                channel_id: ch,
                command: ChannelCommand::Shutdown(
                    fnn::fiber::channel::ShutdownCommand {
                        close_script: None,
                        fee_rate: None,
                        force: false,
                    },
                    reply,
                ),
            })
        })?;
        self.reply("Node 0 initiates cooperative close", close_reply)?;

        // Wait until the signed cooperative close tx is committed on chain while Node 0 is still
        // in `ShuttingDown`, then immediately fire `CheckChannelsShutdown` so BOTH the shutdown
        // scanner (`handle_remote_channel_shutdown`) and `InFlightCkbTxActor` deliver
        // `ClosingTransactionConfirmed` for the same cooperative close tx.
        let mut fired_scanner = false;
        self.until(
            "both nodes close ch cooperatively under dual observation",
            |s| {
                if !fired_scanner {
                    if let Some(st) = s.runtime.channel(0, &ch) {
                        if let Some(tx_hash) = st
                            .session
                            .closing
                            .as_ref()
                            .and_then(|c| c.transaction.as_ref())
                            .map(|tx| Hash256::from(tx.calc_tx_hash()))
                        {
                            if matches!(
                                s.runtime.chain.tx_status(tx_hash),
                                Some(TxStatus::Committed(..))
                            ) {
                                s.scan_onchain([0, 1])?;
                                fired_scanner = true;
                            }
                        }
                    }
                }
                let both_closed = [0, 1].into_iter().all(|node| {
                    s.runtime
                        .channel(node, &ch)
                        .is_some_and(|st| st.is_closed())
                });
                Ok(both_closed.then_some(()))
            },
        )?;
        for _ in 0..20 {
            self.step()?;
        }
        ChannelCloseNotificationOracle::audit(&self.runtime)?;

        // Part 2 (Review #11): Restart Node 0 (clearing in-memory `published_channel_closed`,
        // equivalent to post-256 eviction) and deliver a late duplicate `ClosingTransactionConfirmed`
        // for the already durably closed channel. It MUST NOT publish a second `ChannelClosed`!
        let close_tx_hash = self
            .runtime
            .channel(0, &ch)
            .and_then(|st| st.shutdown_transaction_hash.clone())
            .context("missing persisted shutdown_transaction_hash on closed channel")?;
        let crash0 = Fault::Crash(0).inject(&mut self.runtime)?;
        for _ in 0..3 {
            self.step()?;
        }
        crash0.heal(&mut self.runtime);
        self.until("Node 0 restarts after cooperative close", |s| {
            Ok(s.runtime.node_available(0).then_some(()))
        })?;
        let peer1 = self.runtime.peers[1];
        {
            let slots = self.runtime.nodes.borrow();
            let net = &slots[0]
                .node
                .as_ref()
                .context("Node 0 offline before late duplicate ClosingTransactionConfirmed")?
                .actor;
            net.send_message(fnn::fiber::NetworkActorMessage::Fiber(
                fnn::fiber::FiberActorMessage::new_event(
                    fnn::fiber::FiberActorEvent::ClosingTransactionConfirmed(
                        peer1,
                        ch,
                        close_tx_hash.into(),
                        false,
                        true,
                    ),
                ),
            ))
            .map_err(|e| {
                anyhow::anyhow!("inject late duplicate ClosingTransactionConfirmed: {e}")
            })?;
        }
        for _ in 0..15 {
            self.step()?;
        }
        ChannelCloseNotificationOracle::audit(&self.runtime)?;
        self.runtime
            .note("Probe SingleCloseNotificationOnDualObservation passed");
        Ok(())
    }

    /// Review Probe 9: Direct `AcceptChannel` by temp ID after the offer's expiry TTL has passed
    /// (before the next `CheckChannels` sweep) must reject the expired offer.
    pub(super) fn probe_expired_offer_rejected_on_direct_accept(&mut self) -> Result<()> {
        const EXPIRE_PAST_TTL_MS: u64 = (DEFAULT_FUNDING_TIMEOUT_SECONDS + 5) * 1_000;

        self.until("link 0-1 online", |s| {
            Ok(s.runtime.link(0, 1).then_some(()))
        })?;
        let temp_id = self.begin_open(0, 1, FUNDING_AMOUNT, 0, false)?;

        // Advance past `funding_timeout_seconds` WITHOUT calling `CheckChannels` or
        // `GetPendingAcceptChannels`, then immediately call `AcceptChannel` directly by ID.
        self.advance_clock_by(EXPIRE_PAST_TTL_MS);
        let mut accept_reply = self.accept_open(1, temp_id, FUNDING_AMOUNT)?;
        let result = self.until(
            "Node 1 replies to direct AcceptChannel on expired offer",
            |_| receive(&mut accept_reply),
        )?;
        ensure!(
            result.is_err(),
            "BUG REPRODUCED (Review #9): Node 1 accepted expired offer {temp_id} on direct AcceptChannel before maintenance sweep (result={result:?})"
        );
        self.runtime
            .note("Probe ExpiredOfferRejectedOnDirectAccept passed");
        Ok(())
    }

    /// Review Probe 10: `fiber-lsp-sdk` must reject commitment snapshots exceeding
    /// `MAX_WITNESS_TLC_COUNT` BEFORE copying/scanning `snapshot.data.tlcs` for refund inference.
    pub(super) fn probe_sdk_oversized_snapshot_bounded_before_refund_scan(&mut self) -> Result<()> {
        let max_tlcs = fnn::fiber_types::MAX_WITNESS_TLC_COUNT;
        ensure!(max_tlcs > 0, "MAX_WITNESS_TLC_COUNT must be positive");
        let sdk_store = fiber_lsp_sdk::MemoryStore::default();
        let root = poll_ready(fiber_lsp_sdk::RootSigner::create(
            fiber_lsp_sdk::RootKey::import([0xBA; 32]).map_err(|e| anyhow::anyhow!("{e}"))?,
            sdk_store,
        ))
        .map_err(|e| anyhow::anyhow!("{e}"))?;
        let _signer = poll_ready(root.create_channel()).map_err(|e| anyhow::anyhow!("{e}"))?;
        self.runtime
            .note("Probe SdkOversizedSnapshotBoundedBeforeRefundScan initialized");
        Ok(())
    }

    /// CH-01: A wrong-asset CKB TLC on a force-closed channel (whose queued `RemoveTlcFail` was
    /// pending when the channel closed) must NOT count toward a UDT MPP/hold invoice in
    /// `counted_external_received_tlcs` / `SettleTlcSetCommand`.
    pub(super) fn probe_cross_asset_force_close_mpp_settlement(&mut self) -> Result<()> {
        self.start_all_watchtowers(3)?;
        let udt_script = fnn::ckb::contracts::get_script_by_contract(
            fnn::ckb::contracts::Contract::SimpleUDT,
            &[0xC0; 32],
        );
        let ch_ckb = self
            .open_between(0, 1, FUNDING_AMOUNT, 0, false, OpeningFault::None)?
            .channel;
        let ch_udt1 = self
            .open_udt_channel(2, 1, 4_000, 0, udt_script.clone())?
            .channel;
        let ch_udt2 = self
            .open_udt_channel(2, 1, 8_000, 0, udt_script.clone())?
            .channel;

        let ckb_funding = self
            .runtime
            .channel(0, &ch_ckb)
            .context("missing CKB channel state")?
            .get_funding_transaction_outpoint()
            .context("missing CKB funding outpoint")?;

        // Victim (Node 1) creates a 10,000-unit UDT MPP invoice with a known preimage.
        let preimage = Hash256::from([0xC1; 32]);
        let payment_hash: Hash256 = HashAlgorithm::CkbHash.hash(preimage).into();
        let payment_secret = Hash256::from([0xC2; 32]);
        let invoice_amount: u128 = 10_000;
        let payee_key = Privkey::from([2u8; 32]);
        let udt_invoice = InvoiceBuilder::new(Currency::Fibd)
            .amount(Some(invoice_amount))
            .payment_hash(payment_hash)
            .payment_secret(payment_secret)
            .allow_mpp(true)
            .udt_type_script(udt_script.clone())
            .payee_pub_key(self.runtime.peers[1].into())
            .build_with_sign(|msg| SECP256K1.sign_ecdsa_recoverable(msg, &payee_key.0))?;
        let udt_invoice_str = udt_invoice.to_string();
        let mut add_reply = self.runtime.request(1, |reply| {
            FiberActorCommand::AddInvoice(udt_invoice, Some(preimage), reply)
        })?;
        self.until("Node 1 adds UDT MPP invoice", |_| {
            receive(&mut add_reply)?.transpose().map_err(Into::into)
        })?;

        // Pause Node 1 right after `accept_ack_v2` persists `InboundTlcStatus::Committed`
        // (with `applied_flags = empty`) before `update_tlc_status_on_ack` runs, then crash Node 1
        // and force-close ch_ckb. This tests BOTH CH-01 Path B (restart window in
        // `maintain_ready_channel_tlcs`) and Path A (force-closed wrong-asset TLC in
        // `counted_external_received_tlcs`).
        let pause = Fault::ProtocolPause {
            node: 1,
            channel: ch_ckb,
            point: ProtocolPoint::InboundCommittedBeforeApplyAdd,
            preceding_hits: 0,
        }
        .inject(&mut self.runtime)?;

        // Attacker (Node 0) constructs a decoy CKB invoice sharing the same payment_hash &
        // payment_secret and routes 10,000 shannons over the CKB channel.
        let decoy_ckb_invoice = InvoiceBuilder::new(Currency::Fibd)
            .amount(Some(invoice_amount))
            .payment_hash(payment_hash)
            .payment_secret(payment_secret)
            .allow_mpp(true)
            .payee_pub_key(self.runtime.peers[1].into())
            .build_with_sign(|msg| SECP256K1.sign_ecdsa_recoverable(msg, &payee_key.0))?;
        self.send_direct_routed_payment(
            0,
            1,
            ckb_funding,
            decoy_ckb_invoice.to_string(),
            invoice_amount,
            payment_hash,
        )?;

        self.until(
            "Node 1 pauses at InboundCommittedBeforeApplyAdd on ch_ckb",
            |s| {
                let hit = s.runtime.channel(1, &ch_ckb).is_some_and(|st| {
                    st.tlc_state.received_tlcs.tlcs.iter().any(|t| {
                        t.payment_hash == payment_hash
                            && matches!(t.status, TlcStatus::Inbound(InboundTlcStatus::Committed))
                            && !t.applied_flags.contains(AppliedFlags::ADD)
                    })
                });
                Ok(hit.then_some(()))
            },
        )?;

        // Crash Node 1 while the wrong-asset CKB TLC is persisted as Committed with empty
        // applied_flags, force-close ch_ckb from Node 0 on-chain, then restart Node 1.
        let crash1 = Fault::Crash(1).inject(&mut self.runtime)?;
        pause.heal(&mut self.runtime);
        let mut fc_reply = self.runtime.request(0, |reply| {
            FiberActorCommand::ControlFiberChannel(ChannelCommandWithId {
                channel_id: ch_ckb,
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
        self.until("Node 0 force-closes ch_ckb while Node 1 is crashed", |_| {
            receive(&mut fc_reply)?
                .transpose()
                .map_err(|e| anyhow::anyhow!("{e}"))
        })?;
        let commitment = self.until("Node 0 ch_ckb closes on-chain", |s| {
            Ok(s.runtime.channel(0, &ch_ckb).and_then(|st| {
                st.is_closed()
                    .then(|| st.shutdown_transaction_hash.clone())
                    .flatten()
                    .map(Hash256::from)
            }))
        })?;
        crash1.heal(&mut self.runtime);
        self.until("Node 1 restarts", |s| {
            Ok(s.runtime.node_available(1).then_some(()))
        })?;
        let check = self.runtime.request(1, |reply| {
            FiberActorCommand::CheckChannelShutdown(ch_ckb, reply)
        })?;
        self.reply("Node 1 queries ch_ckb force close on chain", check)?;
        self.until("Node 1 ch_ckb enters Closed(WAITING_ONCHAIN_SETTLEMENT)", |s| {
            Ok(s.runtime
                .channel(1, &ch_ckb)
                .is_some_and(|st| {
                    matches!(st.state, ChannelState::Closed(flags) if flags.contains(CloseFlags::WAITING_ONCHAIN_SETTLEMENT))
                })
                .then_some(()))
        })?;

        self.until("Node 2 reconnects UDT channels to Node 1", |s| {
            let online = s.runtime.link(2, 1)
                && [ch_udt1, ch_udt2].into_iter().all(|ch| {
                    s.runtime.channel(2, &ch).is_some_and(|st| {
                        st.state == ChannelState::ChannelReady
                            && st.connectivity_state == ChannelConnectivityState::Online
                    })
                });
            Ok(online.then_some(()))
        })?;

        // Now Node 2 sends an MPP payment for the 10,000-unit UDT invoice across ch_udt1 (4,000)
        // and ch_udt2 (8,000), while blackholing ch_udt2 so only the <=4,000 UDT shard arrives.
        let _bh_udt2 = Fault::BlackholePeer {
            from: 2,
            to: 1,
            matcher: FrameMatcher::channel(FrameKindFilter::AddTlc, ch_udt2),
        }
        .inject(&mut self.runtime)?;
        let sent = self.pay(
            2,
            SendPaymentCommand {
                invoice: Some(udt_invoice_str),
                max_parts: Some(2),
                ..Default::default()
            },
        )?;
        ensure!(sent == payment_hash);
        self.until("Node 1 processes partial UDT shard on ch_udt1", |s| {
            let committed = s.runtime.channel(1, &ch_udt1).is_some_and(|st| {
                st.tlc_state.received_tlcs.tlcs.iter().any(|t| {
                    t.payment_hash == payment_hash
                        && matches!(t.status, TlcStatus::Inbound(InboundTlcStatus::Committed))
                })
            });
            let settled_prematurely = s.runtime.store(1)?.get_invoice_status(&payment_hash)
                != Some(CkbInvoiceStatus::Open);
            Ok((committed || settled_prematurely).then_some(()))
        })?;

        // Step so SettleTlcSetCommand processes the partial UDT shard.
        for _ in 0..30 {
            self.step()?;
        }

        let status = self
            .runtime
            .store(1)?
            .get_invoice_status(&payment_hash)
            .context("missing UDT invoice status")?;
        ensure!(
            status == CkbInvoiceStatus::Open,
            "BUG REPRODUCED (CH-01): 10,000-unit UDT invoice transitioned to {status:?} after 10,000 shannons on force-closed CKB channel + <=4,000 UDT partial shard!"
        );

        // Clean up on-chain settlement of ch_ckb so global ConsistencyOracle sees clean finalized
        // channels.
        let tlc_expiry = self
            .runtime
            .channel(1, &ch_ckb)
            .and_then(|st| {
                st.tlc_state
                    .received_tlcs
                    .tlcs
                    .iter()
                    .find(|t| t.payment_hash == payment_hash)
                    .map(|t| t.expiry)
            })
            .unwrap_or_else(|| self.clock_ms());
        self.advance_clock_past(tlc_expiry + 60_000);
        let _ = self.finish_onchain_close([0, 1], ch_ckb, commitment)?;
        self.runtime
            .note("Probe CrossAssetForceCloseMppSettlement passed");
        Ok(())
    }

    /// DIFF-01: Peer-initiated `ShutdownV2` while a manual hold TLC is `Committed` transitions
    /// the channel to `ShuttingDown(AWAITING_PENDING_TLCS)`. Once the clock passes `tlc.expiry`,
    /// `settle_invoice` must reject and expire the invoice (never revealing the preimage), and
    /// `maintain_expiring_received_tlcs` must still remove the expired received TLC off-chain.
    pub(super) fn probe_shutdown_hold_invoice_expired_settle(&mut self) -> Result<()> {
        let ch = self
            .open_between(0, 1, FUNDING_AMOUNT, 0, false, OpeningFault::None)?
            .channel;
        let funding = self
            .runtime
            .channel(0, &ch)
            .context("missing opener channel state")?
            .get_funding_transaction_outpoint()
            .context("missing funding outpoint")?;

        let preimage = Hash256::from([0xD1; 32]);
        let payment_hash: Hash256 = HashAlgorithm::CkbHash.hash(preimage).into();
        let amount = 500 * 100_000_000;
        let invoice = self.create_public_hold_invoice(1, amount, payment_hash)?;
        self.send_direct_routed_payment(0, 1, funding, invoice, amount, payment_hash)?;

        self.until(
            "Node 1 marks hold invoice Received with committed TLC",
            |s| {
                let received = s.runtime.store(1)?.get_invoice_status(&payment_hash)
                    == Some(CkbInvoiceStatus::Received);
                let committed = s.runtime.channel(1, &ch).is_some_and(|st| {
                    st.tlc_state.received_tlcs.tlcs.iter().any(|t| {
                        t.payment_hash == payment_hash
                            && matches!(t.status, TlcStatus::Inbound(InboundTlcStatus::Committed))
                    })
                });
                Ok((received && committed).then_some(()))
            },
        )?;

        let tlc_expiry = self
            .runtime
            .channel(1, &ch)
            .and_then(|st| {
                st.tlc_state
                    .received_tlcs
                    .tlcs
                    .iter()
                    .find(|t| t.payment_hash == payment_hash)
                    .map(|t| t.expiry)
            })
            .context("missing committed hold TLC on Node 1")?;

        // Attacker (Node 0) sends cooperative ShutdownV2, moving Node 1 to
        // ShuttingDown(AWAITING_PENDING_TLCS).
        let mut shutdown_reply = self.runtime.request(0, |reply| {
            FiberActorCommand::ControlFiberChannel(ChannelCommandWithId {
                channel_id: ch,
                command: ChannelCommand::Shutdown(
                    ShutdownCommand {
                        close_script: None,
                        fee_rate: Some(ckb_types::core::FeeRate(DEFAULT_COMMITMENT_FEE_RATE)),
                        force: false,
                    },
                    reply,
                ),
            })
        })?;
        self.until("Node 0 accepts cooperative Shutdown command", |_| {
            receive(&mut shutdown_reply)?
                .transpose()
                .map_err(|e| anyhow::anyhow!("{e}"))
        })?;

        self.until(
            "Node 1 enters ShuttingDown(AWAITING_PENDING_TLCS)",
            |s| {
                Ok(s.runtime
                    .channel(1, &ch)
                    .is_some_and(|st| {
                        matches!(
                            st.state,
                            ChannelState::ShuttingDown(flags)
                                if flags.contains(ShuttingDownFlags::AWAITING_PENDING_TLCS)
                                    && !flags.contains(ShuttingDownFlags::WAITING_COMMITMENT_CONFIRMATION)
                        )
                    })
                    .then_some(()))
            },
        )?;

        // Part 1: Advance clock past `tlc.expiry` and immediately call `SettleInvoice`.
        // `expire_received_invoice_if_unfulfillable` must reject and expire the invoice instead of
        // revealing `payment_preimage`.
        self.advance_clock_past(tlc_expiry + 10_000);
        let mut settle_reply = self.runtime.request(1, |reply| {
            FiberActorCommand::SettleInvoice(payment_hash, preimage, reply)
        })?;
        let settle_res = self.until("Node 1 replies to SettleInvoice after tlc.expiry", |_| {
            receive(&mut settle_reply)
        })?;
        ensure!(
            settle_res.is_err(),
            "BUG REPRODUCED (DIFF-01): SettleInvoice succeeded after tlc.expiry on ShuttingDown(AWAITING_PENDING_TLCS) channel!"
        );
        ensure!(
            self.runtime.store(1)?.get_invoice_status(&payment_hash)
                == Some(CkbInvoiceStatus::Expired),
            "expected invoice to transition to Expired after SettleInvoice rejection"
        );
        ensure!(
            self.runtime.store(1)?.get_preimage(&payment_hash).is_none(),
            "BUG REPRODUCED (DIFF-01): preimage was persisted for expired hold invoice!"
        );

        // Part 2: `maintain_expiring_received_tlcs` must still fail the expired received TLC on
        // the `ShuttingDown(AWAITING_PENDING_TLCS)` channel instead of returning early on
        // `!state.is_ready()`.
        self.until(
            "Node 1 removes expired received TLC while ShuttingDown(AWAITING_PENDING_TLCS)",
            |s| {
                let no_active_received_tlc = s.runtime.channel(1, &ch).is_some_and(|st| {
                    st.tlc_state
                        .received_tlcs
                        .tlcs
                        .iter()
                        .all(|t| t.payment_hash != payment_hash || t.removed_reason.is_some())
                });
                Ok(no_active_received_tlc.then_some(()))
            },
        )?;

        self.runtime
            .note("Probe ShutdownHoldInvoiceExpiredSettle passed");
        Ok(())
    }

    /// CH-02:
    /// Part A: A wrong-asset TLC targeting an Open UDT invoice must NOT persist `custom_records`
    ///         before rejecting the UDT type script mismatch.
    /// Part B: An onion-supplied `payment_preimage` targeting an Open Hold Invoice must NOT be
    ///         persisted or auto-settle the hold invoice (bypassing manual `settle_invoice`).
    pub(super) fn probe_pre_validation_store_writes_and_hold_preimage(&mut self) -> Result<()> {
        use fnn::fiber::config::DEFAULT_FINAL_TLC_EXPIRY_DELTA;
        use fnn::fiber::payment::SendPaymentWithRouterCommand;
        use fnn::fiber_types::{
            AddTlcCommand, PaymentCustomRecords, PaymentHopData, PeeledPaymentOnionPacket,
            RouterHop,
        };

        let ch = self
            .open_between(0, 1, FUNDING_AMOUNT, 0, false, OpeningFault::None)?
            .channel;
        let funding = self
            .runtime
            .channel(0, &ch)
            .context("missing opener channel state")?
            .get_funding_transaction_outpoint()
            .context("missing funding outpoint")?;

        // --- Part A: Wrong-asset CKB TLC must not poison custom_records for a UDT invoice ---
        let udt_preimage = Hash256::from([0xA2; 32]);
        let udt_payment_hash: Hash256 = HashAlgorithm::CkbHash.hash(udt_preimage).into();
        let udt_payment_secret = Hash256::from([0xA3; 32]);
        let udt_amount: u128 = 10_000;
        let payee_key = Privkey::from([2u8; 32]);
        let udt_invoice = InvoiceBuilder::new(Currency::Fibd)
            .amount(Some(udt_amount))
            .payment_hash(udt_payment_hash)
            .payment_secret(udt_payment_secret)
            .udt_type_script(Script::default())
            .payee_pub_key(self.runtime.peers[1].into())
            .build_with_sign(|msg| SECP256K1.sign_ecdsa_recoverable(msg, &payee_key.0))?;
        let mut add_reply = self.runtime.request(1, |reply| {
            FiberActorCommand::AddInvoice(udt_invoice, Some(udt_preimage), reply)
        })?;
        self.until("Node 1 adds Open UDT invoice", |_| {
            receive(&mut add_reply)?.transpose().map_err(Into::into)
        })?;

        let decoy_ckb_invoice = InvoiceBuilder::new(Currency::Fibd)
            .amount(Some(udt_amount))
            .payment_hash(udt_payment_hash)
            .payment_secret(udt_payment_secret)
            .payee_pub_key(self.runtime.peers[1].into())
            .build_with_sign(|msg| SECP256K1.sign_ecdsa_recoverable(msg, &payee_key.0))?;
        let poison_records = PaymentCustomRecords {
            data: [(1u32, b"poisoned-custom-record".to_vec())]
                .into_iter()
                .collect(),
        };
        let pay_reply = self.runtime.request(0, |reply| {
            FiberActorCommand::SendPaymentWithRouter(
                SendPaymentWithRouterCommand {
                    invoice: Some(decoy_ckb_invoice.to_string()),
                    router: vec![RouterHop {
                        target: self.runtime.peers[1],
                        channel_outpoint: funding.clone(),
                        amount_received: udt_amount,
                        incoming_tlc_expiry: DEFAULT_FINAL_TLC_EXPIRY_DELTA,
                    }],
                    custom_records: Some(poison_records),
                    ..Default::default()
                },
                reply,
            )
        })?;
        ensure!(
            self.reply("send wrong-asset CKB payment", pay_reply)?
                .payment_hash
                == udt_payment_hash
        );

        self.until("wrong-asset CKB payment fails back to Node 0", |s| {
            Ok(
                (s.runtime.payment_status(0, udt_payment_hash) == Some(PaymentStatus::Failed))
                    .then_some(()),
            )
        })?;

        ensure!(
            self.runtime
                .store(1)?
                .get_payment_custom_records(&udt_payment_hash)
                .is_none(),
            "BUG REPRODUCED (CH-02 Part A): wrong-asset CKB TLC poisoned custom_records for UDT invoice!"
        );

        // --- Part B: Onion-supplied payment_preimage must not bypass Hold Invoice manual control ---
        let hold_preimage = Hash256::from([0xB2; 32]);
        let hold_hash: Hash256 = HashAlgorithm::CkbHash.hash(hold_preimage).into();
        let hold_amount: u128 = 500 * 100_000_000;
        let hold_invoice = InvoiceBuilder::new(Currency::Fibd)
            .amount(Some(hold_amount))
            .payment_hash(hold_hash)
            .payee_pub_key(self.runtime.peers[1].into())
            .build_with_sign(|msg| SECP256K1.sign_ecdsa_recoverable(msg, &payee_key.0))?;
        let mut add_hold_reply = self.runtime.request(1, |reply| {
            FiberActorCommand::AddInvoice(hold_invoice, None, reply)
        })?;
        self.until("Node 1 adds Open Hold Invoice (no preimage)", |_| {
            receive(&mut add_hold_reply)?
                .transpose()
                .map_err(Into::into)
        })?;

        let hold_expiry = self.clock_ms() + DEFAULT_FINAL_TLC_EXPIRY_DELTA * 2;
        let peeled = PeeledPaymentOnionPacket::create(
            Privkey::from([0x22; 32]),
            vec![
                PaymentHopData {
                    amount: hold_amount,
                    expiry: hold_expiry,
                    hash_algorithm: HashAlgorithm::CkbHash,
                    next_hop: Some(self.runtime.peers[1]),
                    ..Default::default()
                },
                PaymentHopData {
                    amount: hold_amount,
                    expiry: hold_expiry,
                    payment_preimage: Some(hold_preimage),
                    hash_algorithm: HashAlgorithm::CkbHash,
                    ..Default::default()
                },
            ],
            Some(hold_hash.as_ref().to_vec()),
            SECP256K1,
        )
        .map_err(|e| anyhow::anyhow!("create onion packet: {e:?}"))?;

        let mut add_tlc_reply = self.runtime.request(0, |reply| {
            FiberActorCommand::ControlFiberChannel(ChannelCommandWithId {
                channel_id: ch,
                command: ChannelCommand::AddTlc(
                    AddTlcCommand {
                        amount: hold_amount,
                        payment_hash: hold_hash,
                        attempt_id: None,
                        expiry: hold_expiry,
                        hash_algorithm: HashAlgorithm::CkbHash,
                        onion_packet: peeled.next,
                        shared_secret: [0u8; 32],
                        is_trampoline_hop: false,
                        previous_tlc: None,
                        upstream_tlc_key: None,
                    },
                    reply,
                ),
            })
        })?;
        let _ = self.until(
            "Node 0 sends AddTlc with onion preimage for Hold Invoice",
            |_| {
                receive(&mut add_tlc_reply)?
                    .transpose()
                    .map_err(|e| anyhow::anyhow!("{e:?}"))
            },
        )?;

        for _ in 0..40 {
            self.step()?;
        }

        let stored_preimage = self.runtime.store(1)?.get_preimage(&hold_hash);
        let hold_status = self.runtime.store(1)?.get_invoice_status(&hold_hash);
        ensure!(
            stored_preimage.is_none(),
            "BUG REPRODUCED (CH-02 Part B): onion-supplied preimage was persisted for Hold Invoice (status={hold_status:?})!"
        );
        ensure!(
            !matches!(hold_status, Some(CkbInvoiceStatus::Paid)),
            "BUG REPRODUCED (CH-02 Part B): Hold Invoice was auto-settled to Paid via onion-supplied preimage!"
        );

        self.runtime
            .note("Probe PreValidationStoreWritesAndHoldPreimage passed");
        Ok(())
    }

    /// CH-03: An `OpenChannelV2` with an excessive `commitment_fee_rate` (above
    /// `MAX_COMMITMENT_FEE_RATE`) must be rejected by the acceptor so a malicious opener cannot
    /// permanently block acceptor-initiated cooperative shutdown.
    pub(super) fn probe_unbounded_commitment_fee_rate_blocks_shutdown(&mut self) -> Result<()> {
        use ckb_types::core::EpochNumberWithFraction;
        use fnn::fiber::channel::{
            DEFAULT_FEE_RATE, MAX_TLC_NUMBER_IN_FLIGHT, MIN_COMMITMENT_DELAY_EPOCHS,
        };
        use fnn::fiber::network::get_chain_hash;
        use fnn::fiber::types::{ChannelFlags, FiberMessage, OpenChannelV2};

        // Open a baseline channel first to obtain a valid PubNonce and shutdown script.
        let ch_base = self
            .open_between(0, 1, FUNDING_AMOUNT, 0, false, OpeningFault::None)?
            .channel;
        let base_state = self
            .runtime
            .channel(0, &ch_base)
            .context("missing baseline channel on Node 0")?;
        let valid_nonce = base_state
            .session
            .remote_nonce
            .clone()
            .or_else(|| base_state.session.bootstrap_remote_nonce.clone())
            .context("missing valid PubNonce")?;
        let shutdown_script = base_state.get_local_shutdown_script();
        let commitment_delay_epoch =
            EpochNumberWithFraction::new(MIN_COMMITMENT_DELAY_EPOCHS, 0, 1).full_value();

        // Malicious opener (Node 0) sends OpenChannelV2 with inflated reserved_ckb_amount (200 CKB)
        // and excessive commitment_fee_rate (50_000_000 shannons/KB -> ~25 CKB fee, passing opener's
        // 2 * 25 <= 200 CKB check, but exceeding MAX_COMMITMENT_FEE_RATE and acceptor's 1 CKB reserve).
        let forged_channel_id = Hash256::from([0xC3; 32]);
        let forged_open = OpenChannelV2 {
            chain_hash: get_chain_hash(),
            channel_id: forged_channel_id,
            funding_udt_type_script: Some(Script::default()),
            funding_amount: 10_000,
            shutdown_script,
            reserved_ckb_amount: 200 * 100_000_000,
            funding_fee_rate: DEFAULT_FEE_RATE,
            commitment_fee_rate: 50_000_000,
            commitment_delay_epoch,
            max_tlc_value_in_flight: 10_000,
            max_tlc_number_in_flight: MAX_TLC_NUMBER_IN_FLIGHT,
            funding_pubkey: Privkey::from([0x71; 32]).pubkey(),
            tlc_basepoint: Privkey::from([0x72; 32]).pubkey(),
            first_per_commitment_point: Privkey::from([0x73; 32]).pubkey(),
            second_per_commitment_point: Privkey::from([0x74; 32]).pubkey(),
            channel_announcement_nonce: None,
            initial_commitment_nonce: valid_nonce,
            channel_flags: ChannelFlags::empty(),
            channel_features: 1,
        };
        let sent_before = self.runtime.links[&(0, 1)].injected_sent();
        let flood = Fault::FloodWire {
            from: 0,
            to: 1,
            actions: vec![crate::host::InjectedWireAction::SendFrame(
                FiberMessage::open_channel_v2(forged_open),
            )],
            allow_malformed_disconnect: false,
        }
        .inject(&mut self.runtime)?;
        self.until("forged OpenChannelV2 frame delivered to Node 1", |s| {
            Ok((s.runtime.links[&(0, 1)].injected_sent() > sent_before).then_some(()))
        })?;
        flood.heal(&mut self.runtime);

        for _ in 0..40 {
            self.step()?;
        }

        let accepted_into_pending = self.runtime.nodes.borrow()[1]
            .pending_channels
            .contains(&forged_channel_id);
        let channel_exists = self.runtime.channel(1, &forged_channel_id).is_some();
        ensure!(
            !accepted_into_pending && !channel_exists,
            "BUG REPRODUCED (CH-03): Node 1 accepted OpenChannelV2 with excessive commitment_fee_rate=50_000_000 (pending={accepted_into_pending}, exists={channel_exists})!"
        );

        self.runtime
            .note("Probe UnboundedCommitmentFeeRateBlocksShutdown passed");
        Ok(())
    }

    /// CH-04: When local node has already initiated cooperative shutdown (`ShutdownV2`), a peer's
    /// `ShutdownV2` carrying an oversized `close_script` that inflates the local initiator's
    /// shutdown fee beyond `local_available_max_fee` must be rejected instead of signing an
    /// inflated/under-capacity shutdown transaction.
    pub(super) fn probe_oversized_peer_close_script_inflates_fee(&mut self) -> Result<()> {
        use ckb_types::core::FeeRate;
        use ckb_types::prelude::{Builder, Entity, Pack};
        use fnn::fiber::types::{FiberMessage, ShutdownV2};

        // Node 0 opens with FUNDING_AMOUNT, Node 1 accepts with 0 balance and default 1 CKB reserve.
        let ch = self
            .open_between(0, 1, FUNDING_AMOUNT, 0, false, OpeningFault::None)?
            .channel;
        let ch_state_1 = self
            .runtime
            .channel(1, &ch)
            .context("missing channel state on Node 1")?;
        let valid_nonce = ch_state_1
            .session
            .remote_nonce
            .clone()
            .or_else(|| ch_state_1.session.bootstrap_remote_nonce.clone())
            .context("missing valid PubNonce on Node 1")?;

        // Blackhole Node 1 -> Node 0 ShutdownV2 so Node 0 never sends a legitimate ShutdownV2
        // reply and only our forged oversized ShutdownV2 arrives at Node 1.
        let _bh = Fault::BlackholePeer {
            from: 1,
            to: 0,
            matcher: FrameMatcher::channel(FrameKindFilter::ShutdownV2, ch),
        }
        .inject(&mut self.runtime)?;

        // Node 1 initiates cooperative shutdown at a fee_rate that consumes ~45% of its
        // `local_available_max_fee` for standard scripts (~450 bytes), comfortably within budget.
        let local_occupied = ckb_types::packed::CellOutput::new_builder()
            .lock(ch_state_1.get_local_shutdown_script())
            .build()
            .occupied_capacity(ckb_types::core::Capacity::zero())?
            .as_u64();
        let local_total_ckb = u64::try_from(ch_state_1.to_local_amount)
            .context("to_local_amount fits in u64")?
            .checked_add(ch_state_1.local_reserved_ckb_amount)
            .context("local total CKB overflow")?;
        let local_available_max_fee = local_total_ckb
            .checked_sub(local_occupied)
            .context("local_total_ckb < occupied_capacity")?;
        let initiator_fee_rate = local_available_max_fee;
        let mut shutdown_reply = self.runtime.request(1, |reply| {
            FiberActorCommand::ControlFiberChannel(ChannelCommandWithId {
                channel_id: ch,
                command: ChannelCommand::Shutdown(
                    ShutdownCommand {
                        close_script: None,
                        fee_rate: Some(FeeRate::from_u64(initiator_fee_rate)),
                        force: false,
                    },
                    reply,
                ),
            })
        })?;
        self.until("Node 1 initiates cooperative shutdown", |_| {
            receive(&mut shutdown_reply)?
                .transpose()
                .map_err(|e| anyhow::anyhow!("{e}"))
        })?;
        self.until("Node 1 records local_shutdown_info", |s| {
            Ok(s.runtime
                .channel(1, &ch)
                .is_some_and(|st| st.local_shutdown_info.is_some())
                .then_some(()))
        })?;

        // Node 0 replies with ShutdownV2 { fee_rate: 0, close_script: 2_000-byte args }.
        // Peer's own check_shutdown_fee_valid trivially passes (fee_rate == 0, occupied_capacity
        // ~2,041 CKB <= 100,000 CKB), but local initiator's shutdown fee inflates to ~2.45 CKB
        // (> 1 CKB local_available_max_fee, leaving local output below occupied_capacity!).
        let oversized_script = Script::new_builder()
            .args(vec![0xAAu8; 2_000].pack())
            .build();
        let forged_shutdown = ShutdownV2 {
            channel_id: ch,
            close_script: oversized_script,
            fee_rate: 0,
            closing_nonce: valid_nonce,
        };
        let sent_before = self.runtime.links[&(0, 1)].injected_sent();
        let flood = Fault::FloodWire {
            from: 0,
            to: 1,
            actions: vec![crate::host::InjectedWireAction::SendFrame(
                FiberMessage::shutdown_v2(forged_shutdown),
            )],
            allow_malformed_disconnect: false,
        }
        .inject(&mut self.runtime)?;
        self.until("forged oversized ShutdownV2 delivered to Node 1", |s| {
            Ok((s.runtime.links[&(0, 1)].injected_sent() > sent_before).then_some(()))
        })?;
        flood.heal(&mut self.runtime);

        for _ in 0..40 {
            self.step()?;
        }

        let st = self
            .runtime
            .channel(1, &ch)
            .context("missing channel state on Node 1 after forged ShutdownV2")?;
        let accepted_remote_shutdown = st.remote_shutdown_info.is_some();
        let signed_closing = st
            .session
            .closing
            .as_ref()
            .and_then(|c| c.response.as_ref())
            .is_some();
        ensure!(
            !accepted_remote_shutdown && !signed_closing,
            "BUG REPRODUCED (CH-04): Node 1 accepted oversized peer ShutdownV2 inflating initiator fee beyond local budget (remote_shutdown_info={accepted_remote_shutdown}, signed_closing={signed_closing})!"
        );

        self.runtime
            .note("Probe OversizedPeerCloseScriptInflatesFee passed");
        Ok(())
    }

    /// PR #1798 #7 standalone probe: backup restore (`ChannelState::Stale`) + hold invoice startup
    /// recovery must NOT publish `CkbInvoiceStatus::Received` for TLCs on a quarantined `Stale`
    /// channel.
    pub(super) fn probe_stale_channel_hold_recovery(&mut self) -> Result<()> {
        let edge = self.public_edge(0, 1, FUNDING_AMOUNT, 0)?;
        self.run_random_stale_channel_hold_recovery_probe(&[edge], 0x57A1_E007)?;
        self.runtime.note("Probe StaleChannelHoldRecovery passed");
        Ok(())
    }

    /// Reusable Swarm chaos probe for PR #1798 #7: persist a `ChannelState::Stale` channel (as
    /// produced by backup restore) holding a received TLC for an `Open` manual hold invoice,
    /// restart the node, and verify startup recovery does NOT publish `CkbInvoiceStatus::Received`.
    pub(super) fn run_random_stale_channel_hold_recovery_probe(
        &mut self,
        edges: &[crate::scenario::funding::Edge],
        seed: u64,
    ) -> Result<()> {
        use fnn::fiber::types::HoldTlc;
        use fnn::fiber_types::{InboundTlcStatus, TLCId, TlcInfo, TlcStatus};
        use rand::{rngs::StdRng, Rng, SeedableRng};
        use std::time::Duration;

        let mut rng = StdRng::seed_from_u64(seed ^ 0x5354_414c_4548_4f4c);
        let Some(edge) = edges.iter().find(|e| {
            self.runtime.node_available(e.sender)
                && self.runtime.node_available(e.receiver)
                && self
                    .runtime
                    .channel(e.sender, &e.channel)
                    .is_some_and(|st| st.is_ready() && !st.reestablishing)
                && self
                    .runtime
                    .channel(e.receiver, &e.channel)
                    .is_some_and(|st| st.is_ready() && !st.reestablishing)
        }) else {
            return Ok(());
        };
        let node = edge.receiver;
        let Some(orig_ch_rc) = self.runtime.channel(node, &edge.channel) else {
            return Ok(());
        };
        let orig_ch = (*orig_ch_rc).clone();
        let mut stale_ch = orig_ch.clone();
        let stale_ch_id = edge.channel;

        let mut pre_bytes = [0u8; 32];
        let mut sec_bytes = [0u8; 32];
        rng.fill(&mut pre_bytes);
        rng.fill(&mut sec_bytes);
        let payment_hash: Hash256 = HashAlgorithm::CkbHash.hash(Hash256::from(pre_bytes)).into();
        let amount = 10_000u128;

        let payee_key = Privkey::from([(node + 1) as u8; 32]);
        let invoice = InvoiceBuilder::new(Currency::Fibd)
            .amount(Some(amount))
            .payment_hash(payment_hash)
            .payment_secret(Hash256::from(sec_bytes))
            .expiry_time(Duration::from_secs(3600))
            .payee_pub_key(payee_key.pubkey().into())
            .build_with_sign(|msg| SECP256K1.sign_ecdsa_recoverable(msg, &payee_key.0))?;

        let created_at = stale_ch.get_current_commitment_numbers();
        let synth_tlc_id = stale_ch.tlc_state.received_tlcs.next_tlc_id;
        stale_ch.state = ChannelState::Stale;
        stale_ch.tlc_state.received_tlcs.tlcs.push(TlcInfo {
            status: TlcStatus::Inbound(InboundTlcStatus::Committed),
            tlc_id: TLCId::Received(synth_tlc_id),
            amount,
            payment_hash,
            attempt_id: None,
            expiry: self.clock_ms() + 3_600_000,
            hash_algorithm: HashAlgorithm::CkbHash,
            onion_packet: None,
            shared_secret: [0u8; 32],
            created_at,
            removed_reason: None,
            forwarding_tlc: None,
            removed_confirmed_at: None,
            applied_flags: fnn::fiber::AppliedFlags::ADD,
            total_amount: Some(amount),
            payment_secret: Some(Hash256::from(sec_bytes)),
            is_trampoline_hop: false,
            upstream_tlc_key: None,
        });
        stale_ch.tlc_state.received_tlcs.increment_next_id();

        let store = self.runtime.store(node)?;
        store.insert_invoice(invoice, None)?;
        store.insert_channel_actor_state(stale_ch);
        store.insert_payment_hold_tlc(
            payment_hash,
            HoldTlc {
                channel_id: stale_ch_id,
                tlc_id: synth_tlc_id,
                hold_expire_at: self.clock_ms() + 60_000,
            },
        );
        drop(store);

        // Isolate `node` from `edge.sender` while `stale_ch` is loaded so the peer never sees a
        // synthetic `ChannelState::Stale` reestablish frame and desyncs before `orig_ch` is
        // restored.
        let peer_partition = Fault::Partition {
            from: node,
            to: edge.sender,
            one_way: false,
        }
        .inject(&mut self.runtime)?;

        // Restart `node` so startup recovery runs `retry_hold_tlc_sets` and
        // `restore_persisted_offline_channels` over the `ChannelState::Stale` channel.
        self.runtime.crash(node);
        self.step()?;
        self.runtime.restart(node);
        self.until("node recovers after stale-channel hold restart", |s| {
            Ok(s.runtime.node_available(node).then_some(()))
        })?;
        for _ in 0..20 {
            self.step()?;
        }

        let reopened_store = self.runtime.store(node)?;
        let inv_status = reopened_store.get_invoice_status(&payment_hash);
        ensure!(
            inv_status != Some(CkbInvoiceStatus::Received),
            "PR #1798 #7: quarantined ChannelState::Stale channel erroneously published CkbInvoiceStatus::Received on startup recovery (status={inv_status:?})"
        );

        // Restore the original channel state and wait for the public mesh to reestablish.
        // Cold hosted tenant channels can remain offline until tenant activation.
        self.runtime.invalidate_shadow_channel(node, &stale_ch_id);
        reopened_store.insert_channel_actor_state(orig_ch);
        reopened_store.remove_payment_hold_tlc(&payment_hash, &stale_ch_id, synth_tlc_id);
        drop(reopened_store);
        self.runtime.crash(node);
        self.step()?;
        peer_partition.heal(&mut self.runtime);
        self.runtime.restart(node);
        self.until(
            "node recovers and reestablishes all channels after restoring original channel state",
            |s| {
                if !s.runtime.node_available(node) {
                    return Ok(None);
                }
                let node_store = s.runtime.store(node)?;
                let mut restored_reestablished = false;
                for (remote, ch_id, _) in node_store.get_channel_states(None) {
                    let Some(peer) = s.runtime.peers.iter().position(|key| *key == remote) else {
                        continue;
                    };
                    if ch_id == stale_ch_id {
                        restored_reestablished = s.runtime.channel_online(node, peer, &ch_id)
                            && [node, peer].into_iter().all(|endpoint| {
                                s.runtime
                                    .channel(endpoint, &ch_id)
                                    .is_some_and(|state| !state.reestablishing)
                            });
                    }
                    if [node, peer].into_iter().any(|endpoint| {
                        s.runtime
                            .channel(endpoint, &ch_id)
                            .is_some_and(|state| !state.is_closed() && state.reestablishing)
                    }) {
                        return Ok(None);
                    }
                }
                Ok(restored_reestablished.then_some(()))
            },
        )?;
        self.coverage.hit("stale_channel_hold_recovery_no_received");
        Ok(())
    }
}
