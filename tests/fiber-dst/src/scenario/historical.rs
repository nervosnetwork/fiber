//! Track B P0 historical security and funds-at-risk regression probes on real Fiber V2 actors:
//! - Probe 1 (`bug-554f7c64`): Expiring received TLC with authorized preimage -> autonomous
//!   `maintain_expiring_received_tlcs` force-close + watchtower on-chain preimage claim.
//! - Probe 2 (`bug-9a561b3e`): Remote force-close with preceding unrevoked commitment omitting a
//!   `LocalAnnounced` TLC -> clean on-chain reconciliation without stalling.
//! - Probe 3 (`bug-f3322ed9`): Initiator-side malicious underfunded peer `TxUpdate` -> `TxAbort`
//!   rejection and clean funding cleanup (`check_peer_funding_covers_total`).
//! - Probe 4 (`bug-1d000518`, `bug-7d262bb0`, `bug-704a48c8`): Same-`payment_hash` forwarded TLC
//!   vs local invoice isolation + `HoldTlcSettledBeforeRelay` crash recovery + concurrent same-hash
//!   MPP hold-set preimage retention.
//! - Probe 5 (`bug-2c039dcf`, `bug-811db5bc`): Trampoline inner/outer `hash_algorithm` mismatch
//!   rejection + upstream trampoline channel force-close while downstream settles.
//! - Probe 6 (`bug-270c850d`, `bug-7a61b748`, `90d078d3`): `AnnouncementSignatures` no-replay
//!   once ready + 5-channel parallel `ReestablishChannels` recovery.
//! - Probe 7 (`a1550c68`): Watchtower mid-pagination RPC error abort (`get_transactions_next_page`)
//!   + `WatchtowerTxSent` dual-write crash recovery.

use std::time::Duration;

use anyhow::{ensure, Context, Result};
use ckb_types::core::EpochNumberWithFraction;
use ckb_types::packed::Transaction;
use fnn::fiber::config::{DEFAULT_FINAL_TLC_EXPIRY_DELTA, MILLI_SECONDS_PER_EPOCH};
use fnn::fiber::payment::{SendPaymentCommand, SendPaymentWithRouterCommand};
use fnn::fiber::types::{AddTlc, FiberMessage, TxUpdate};
use fnn::fiber::{
    ChannelConnectivityState, ChannelState, FiberActorCommand, Hash256, PaymentStatus, Privkey,
};
use fnn::fiber_types::{CloseFlags, HashAlgorithm, NodeId, RouterHop};
use fnn::invoice::{CkbInvoiceStatus, Currency, InvoiceBuilder, InvoiceStore};
use fnn::watchtower::WatchtowerStore;
use secp256k1::SECP256K1;

use crate::chain_fault::{ChainEndpoint, ChainFault};
use crate::host::{FrameKindFilter, FrameMatcher, InjectedWireAction, NAMES};

use super::faults::{Fault, ProtocolPoint};
use super::funding::OpeningFault;
use super::{receive, Driver, FUNDING_AMOUNT};

fn tlc_expiry_delay_ms(commitment_delay_epoch: u64) -> u64 {
    let delay_epoch = EpochNumberWithFraction::from_full_value(commitment_delay_epoch);
    ((delay_epoch.number() as f64 + delay_epoch.index() as f64 / delay_epoch.length() as f64)
        * MILLI_SECONDS_PER_EPOCH as f64
        * 2.0
        / 3.0) as u64
}

impl Driver {
    pub(super) fn historical_p0_regressions(&mut self) -> Result<()> {
        self.start_all_watchtowers(3)?;
        self.probe_expiring_received_tlc_preimage_claim()?;
        self.probe_remote_force_close_omitting_local_announced_tlc()?;
        self.probe_underfunded_peer_tx_update_rejected()?;
        self.probe_same_hash_forward_isolation_and_hold_set()?;
        self.probe_trampoline_hash_algo_and_upstream_close()?;
        self.probe_announcement_signatures_no_replay_and_multi_reestablish()?;
        self.probe_watchtower_mid_pagination_error_and_tx_sent_crash()?;
        self.runtime
            .note("historical_p0_regressions passed all 7 P0 Track B probes");
        Ok(())
    }

    /// Probe 1 (`bug-554f7c64`): Expiring received TLC with authorized preimage triggers
    /// autonomous `maintain_expiring_received_tlcs` force-close and on-chain watchtower claim.
    fn probe_expiring_received_tlc_preimage_claim(&mut self) -> Result<()> {
        let ch = self
            .open_between(0, 1, FUNDING_AMOUNT, 0, false, OpeningFault::None)?
            .channel;
        let funding = self
            .runtime
            .channel(0, &ch)
            .context("missing probe1 opener state")?
            .get_funding_transaction_outpoint()
            .context("missing probe1 funding outpoint")?;

        let pre = Hash256::from([0x51; 32]);
        let hash: Hash256 = HashAlgorithm::CkbHash.hash(pre).into();
        let amount = 800 * 100_000_000;
        let inv = self.create_public_hold_invoice(1, amount, hash)?;
        let reply = self.runtime.request(0, |reply| {
            FiberActorCommand::SendPaymentWithRouter(
                SendPaymentWithRouterCommand {
                    router: vec![RouterHop {
                        target: self.runtime.peers[1],
                        channel_outpoint: funding,
                        amount_received: amount,
                        incoming_tlc_expiry: DEFAULT_FINAL_TLC_EXPIRY_DELTA,
                    }],
                    keysend: None,
                    udt_type_script: None,
                    payment_hash: Some(hash),
                    invoice: Some(inv),
                    custom_records: None,
                    dry_run: false,
                },
                reply,
            )
        })?;
        let _ = self.reply("probe1 send hold payment", reply)?;

        let (tlc_id, tlc_expiry, delay_epoch) = self.until("probe1 payee receives TLC", |s| {
            let st = s.runtime.channel(1, &ch);
            Ok(st.and_then(|st| {
                let tlc = st
                    .tlc_state
                    .received_tlcs
                    .tlcs
                    .iter()
                    .find(|t| t.payment_hash == hash)?;
                (s.runtime.store(1).ok()?.get_invoice_status(&hash)
                    == Some(CkbInvoiceStatus::Received))
                .then_some((tlc.tlc_id, tlc.expiry, st.commitment_delay_epoch))
            }))
        })?;

        // Block all frames from 1 -> 0 on `ch` so payee cannot fulfill off-chain, then authorize preimage!
        self.coverage.arm("p0_expiring_received_tlc_blackhole");
        let bh_remove = Fault::BlackholePeer {
            from: 1,
            to: 0,
            matcher: FrameMatcher::channel(FrameKindFilter::Any, ch),
        }
        .inject(&mut self.runtime)?;
        let mut settle_reply = self.runtime.request(1, |reply| {
            FiberActorCommand::SettleInvoice(hash, pre, reply)
        })?;
        self.until("probe1 payee settles invoice with preimage", |_| {
            receive(&mut settle_reply)?.transpose().map_err(Into::into)
        })?;
        self.until("probe1 RemoveTlc(Fulfill) blackholed on 1->0", |s| {
            Ok(bh_remove.hit(&s.runtime).then_some(()))
        })?;
        self.coverage
            .record_fired("p0_expiring_received_tlc_blackhole", 1);

        // Advance clock into the 2/3 safety window BEFORE expiry so `maintain_expiring_received_tlcs`
        // force-closes autonomously while the preimage claim is still valid on chain!
        let safety_window = tlc_expiry_delay_ms(delay_epoch);
        let target_ms = tlc_expiry.saturating_sub(safety_window / 2);
        let delta = target_ms.saturating_sub(self.clock_ms()).max(1);
        self.advance_clock_by(delta);
        self.notify_channel_event(
            1,
            ch,
            fnn::fiber::channel::ChannelEvent::MaintainChannelTlcs,
        )?;

        let commitment = self.until(
            "probe1 payee autonomously force-closes for expiring received TLC",
            |s| {
                Ok(s.runtime.channel(1, &ch).and_then(|st| {
                    matches!(
                        st.state,
                        ChannelState::Closed(flags)
                            if flags.contains(CloseFlags::UNCOOPERATIVE_LOCAL)
                    )
                    .then(|| st.shutdown_transaction_hash.clone().map(Hash256::from))
                    .flatten()
                }))
            },
        )?;
        bh_remove.heal(&mut self.runtime);
        let _ = self.finish_onchain_close([0, 1], ch, commitment)?;

        self.until(
            "probe1 payer and payee reconcile on-chain preimage claim",
            |s| {
                let ok0 = s.runtime.payment_status(0, hash) == Some(PaymentStatus::Success);
                let ok1 =
                    s.runtime.store(1)?.get_invoice_status(&hash) == Some(CkbInvoiceStatus::Paid);
                Ok((ok0 && ok1).then_some(()))
            },
        )?;
        self.wait_payment_actor(0)?;
        let receipt = self
            .runtime
            .store(1)?
            .get_onchain_tlc_settlement(&NodeId::local(), &ch, tlc_id, &hash)
            .context("probe1 watchtower did not record received TLC preimage receipt")?;
        ensure!(
            receipt.preimage == Some(pre),
            "probe1 watchtower receipt carried wrong preimage"
        );
        self.coverage.hit("p0_expiring_received_tlc_preimage_claim");
        Ok(())
    }

    /// Probe 2 (`bug-9a561b3e`): Remote force-closes with preceding unrevoked commitment that
    /// omits a `LocalAnnounced` TLC on node 0; node 0 must reconcile cleanly without hanging.
    fn probe_remote_force_close_omitting_local_announced_tlc(&mut self) -> Result<()> {
        let ch = self
            .open_between(0, 1, FUNDING_AMOUNT, 0, false, OpeningFault::None)?
            .channel;
        let funding = self
            .runtime
            .channel(0, &ch)
            .context("missing probe2 opener state")?
            .get_funding_transaction_outpoint()
            .context("missing probe2 funding outpoint")?;

        // Blackhole BOTH AddTlc and CommitmentSignedV2 from 0 -> 1 so node 0 holds a
        // `LocalAnnounced` TLC while node 1 only knows the preceding commitment omitting it.
        self.coverage.arm("p0_local_announced_cs_blackhole");
        let bh_cs = Fault::BlackholePeer {
            from: 0,
            to: 1,
            matcher: FrameMatcher::channel(FrameKindFilter::Any, ch),
        }
        .inject(&mut self.runtime)?;

        let pre = Hash256::from([0x52; 32]);
        let hash: Hash256 = HashAlgorithm::CkbHash.hash(pre).into();
        let amount = 500 * 100_000_000;
        let inv = self.create_public_hold_invoice(1, amount, hash)?;
        let reply = self.runtime.request(0, |reply| {
            FiberActorCommand::SendPaymentWithRouter(
                SendPaymentWithRouterCommand {
                    router: vec![RouterHop {
                        target: self.runtime.peers[1],
                        channel_outpoint: funding,
                        amount_received: amount,
                        incoming_tlc_expiry: DEFAULT_FINAL_TLC_EXPIRY_DELTA,
                    }],
                    keysend: None,
                    udt_type_script: None,
                    payment_hash: Some(hash),
                    invoice: Some(inv),
                    custom_records: None,
                    dry_run: false,
                },
                reply,
            )
        })?;
        let _ = self.reply("probe2 send payment", reply)?;

        self.until(
            "probe2 node 0 has LocalAnnounced/offered TLC while CS is blackholed from node 1",
            |s| {
                let n0_has_tlc = s.runtime.channel(0, &ch).is_some_and(|st| {
                    st.tlc_state
                        .offered_tlcs
                        .tlcs
                        .iter()
                        .any(|t| t.payment_hash == hash)
                });
                let n1_has_no_tlc = s
                    .runtime
                    .channel(1, &ch)
                    .is_some_and(|st| st.tlc_state.received_tlcs.tlcs.is_empty());
                Ok((n0_has_tlc && n1_has_no_tlc && bh_cs.hit(&s.runtime)).then_some(()))
            },
        )?;
        self.coverage
            .record_fired("p0_local_announced_cs_blackhole", 1);

        // Node 1 force-closes with its preceding commitment omitting the TLC!
        let commitment = self.confirm_force_close(ch, 1, 0)?;
        bh_cs.heal(&mut self.runtime);
        self.advance_clock_past(self.clock_ms());
        let _ = self.finish_onchain_close([0, 1], ch, commitment)?;

        self.until(
            "probe2 node 0 reconciles omitted LocalAnnounced TLC to Failed without stalling",
            |s| {
                Ok(
                    (s.runtime.payment_status(0, hash) == Some(PaymentStatus::Failed))
                        .then_some(()),
                )
            },
        )?;
        self.wait_payment_actor(0)?;
        self.coverage
            .hit("p0_remote_force_close_omitting_local_announced_tlc");
        Ok(())
    }

    /// Probe 3 (`bug-f3322ed9`): Initiator-side malicious underfunded peer `TxUpdate` must be
    /// rejected via `TxAbort` (`check_peer_funding_covers_total`) without signing or leaking state.
    fn probe_underfunded_peer_tx_update_rejected(&mut self) -> Result<()> {
        self.coverage.arm("p0_underfunded_tx_update_intercept");
        // Intercept node 1's honest `TxUpdate` to node 0 and inject a forged zero-input/zero-output
        // `TxUpdate` instead so node 0's `check_peer_funding_covers_total` rejects it!
        let bh_tx_update = Fault::BlackholePeer {
            from: 1,
            to: 0,
            matcher: FrameMatcher::kind(FrameKindFilter::TxUpdate),
        }
        .inject(&mut self.runtime)?;

        let temp_id = self.begin_open(0, 1, FUNDING_AMOUNT, 0, false)?;
        let accept_reply = self.accept_open(1, temp_id, FUNDING_AMOUNT)?;
        let ch_id = self
            .reply("probe3 accept dual-funded channel", accept_reply)?
            .new_channel_id;

        self.until("probe3 honest peer TxUpdate blackholed", |s| {
            Ok(bh_tx_update.hit(&s.runtime).then_some(()))
        })?;
        self.coverage
            .record_fired("p0_underfunded_tx_update_intercept", 1);

        let forged = FiberMessage::tx_update(TxUpdate {
            channel_id: ch_id,
            tx: Transaction::default(),
        });
        let flood = Fault::FloodWire {
            from: 1,
            to: 0,
            actions: vec![InjectedWireAction::SendFrame(forged)],
            allow_malformed_disconnect: false,
        }
        .inject(&mut self.runtime)?;
        self.until("probe3 forged underfunded TxUpdate sent", |s| {
            Ok(flood.hit(&s.runtime).then_some(()))
        })?;
        flood.heal(&mut self.runtime);
        bh_tx_update.heal(&mut self.runtime);

        self.until(
            "probe3 initiator 0 aborts underfunded peer TxUpdate and cleans up funding record",
            |s| {
                let aborted =
                    s.runtime.funding_aborted(0, ch_id) || s.runtime.funding_aborted(0, temp_id);
                let absent = s.runtime.funding_record_absent(0, ch_id)?;
                Ok((aborted && absent).then_some(()))
            },
        )?;
        // Also ensure node 1 cleaned up cleanly upon receiving node 0's TxAbort.
        self.until("probe3 peer 1 also cleans up aborted opening", |s| {
            Ok(s.runtime.funding_record_absent(1, ch_id)?.then_some(()))
        })?;
        self.coverage.hit("p0_underfunded_peer_tx_update_rejected");
        Ok(())
    }

    /// Probe 4 (`bug-1d000518`, `bug-7d262bb0`, `bug-704a48c8`):
    /// - Relay node 1 holds a local invoice with the SAME `payment_hash` as a forwarded payment
    ///   `0 -> 1 -> 2`; forwarding must NOT erroneously settle relay 1's local invoice.
    /// - Exercise `HoldTlcSettledBeforeRelay` crash recovery during `SettleHoldTlcSet` on a
    ///   multi-channel same-hash MPP hold invoice on node 2 (`bug-7d262bb0`, `bug-704a48c8`).
    fn probe_same_hash_forward_isolation_and_hold_set(&mut self) -> Result<()> {
        let e01 = self.public_edge(0, 1, FUNDING_AMOUNT, 0)?;
        let e12 = self.public_edge(1, 2, FUNDING_AMOUNT, 0)?;
        self.step()?;

        // Part A: Same-hash forwarded payment vs local invoice on relay node 1 (`bug-1d000518`).
        let shared_pre = Hash256::from([0x54; 32]);
        let shared_hash: Hash256 = HashAlgorithm::CkbHash.hash(shared_pre).into();
        let amount = 600 * 100_000_000;
        // Register an invoice with the SAME payment_hash + preimage on relay 1 AND on payee 2!
        let _relay_local_inv = self.create_public_invoice(1, amount, shared_pre)?;
        let payee_inv = self.create_public_invoice(2, amount, shared_pre)?;

        let sent = self.pay(
            0,
            SendPaymentCommand {
                invoice: Some(payee_inv),
                ..Default::default()
            },
        )?;
        ensure!(sent == shared_hash);
        self.until("probe4a forwarded payment settles on payee 2", |s| {
            let ok0 = s.runtime.payment_status(0, shared_hash) == Some(PaymentStatus::Success);
            let ok2 = s.runtime.store(2)?.get_invoice_status(&shared_hash)
                == Some(CkbInvoiceStatus::Paid);
            Ok((ok0 && ok2).then_some(()))
        })?;
        self.wait_payment_actor(0)?;
        // CRITICAL ORACLE (`bug-1d000518`): relay 1's local invoice MUST remain Open (not Paid)!
        let relay_status = self.runtime.store(1)?.get_invoice_status(&shared_hash);
        ensure!(
            relay_status == Some(CkbInvoiceStatus::Open),
            "ORACLE VIOLATION (bug-1d000518): forwarding {shared_hash} mutated relay 1 local invoice to {relay_status:?}"
        );
        self.coverage
            .hit("p0_same_hash_forward_local_invoice_isolated");

        // Part B: 2-channel same-hash hold-set settlement + `HoldTlcSettledBeforeRelay` crash!
        let e12_b = self.public_edge(1, 2, FUNDING_AMOUNT, 0)?;
        self.step()?;
        let mpp_pre = Hash256::from([0x55; 32]);
        let mpp_hash: Hash256 = HashAlgorithm::CkbHash.hash(mpp_pre).into();
        // Exceed single-channel liquidity (FUNDING_AMOUNT) so real MPP splits across `e12` and `e12_b`!
        let mpp_amount = FUNDING_AMOUNT + FUNDING_AMOUNT / 2;
        let mpp_key = Privkey::from([3u8; 32]);
        let mpp_invoice = InvoiceBuilder::new(Currency::Fibd)
            .amount(Some(mpp_amount))
            .payment_hash(mpp_hash)
            .payment_secret(Hash256::from([0x56; 32]))
            .payee_pub_key(self.runtime.peers[2].into())
            .allow_mpp(true)
            .build_with_sign(|msg| SECP256K1.sign_ecdsa_recoverable(msg, &mpp_key.0))?;
        let mpp_inv_str = mpp_invoice.to_string();
        let mut add_reply = self.runtime.request(2, |reply| {
            FiberActorCommand::AddInvoice(mpp_invoice, None, reply)
        })?;
        self.until("probe4b add MPP hold invoice on 2", |_| {
            receive(&mut add_reply)?.transpose().map_err(Into::into)
        })?;
        let sent_mpp = self.pay(
            1,
            SendPaymentCommand {
                invoice: Some(mpp_inv_str),
                max_parts: Some(4),
                ..Default::default()
            },
        )?;
        ensure!(sent_mpp == mpp_hash);
        self.until(
            "probe4b payee 2 receives both same-hash MPP hold TLCs",
            |s| {
                let received = s.runtime.store(2)?.get_invoice_status(&mpp_hash)
                    == Some(CkbInvoiceStatus::Received);
                let both_channels_have_tlc = [e12.channel, e12_b.channel].into_iter().all(|cid| {
                    s.runtime.channel(2, &cid).is_some_and(|st| {
                        st.tlc_state
                            .received_tlcs
                            .tlcs
                            .iter()
                            .any(|t| t.payment_hash == mpp_hash)
                    })
                });
                Ok((received && both_channels_have_tlc).then_some(()))
            },
        )?;

        // Crash payee 2 strictly at `HoldTlcSettledBeforeRelay` after settling the hold invoice!
        self.coverage.arm("pause:HoldTlcSettledBeforeRelay");
        let hold_pause = Fault::ProtocolPause {
            node: 2,
            channel: mpp_hash,
            point: ProtocolPoint::HoldTlcSettledBeforeRelay,
            preceding_hits: 0,
        }
        .inject(&mut self.runtime)?;
        let _settle_reply = self.runtime.request(2, |reply| {
            FiberActorCommand::SettleInvoice(mpp_hash, mpp_pre, reply)
        })?;
        self.until("probe4b payee 2 reaches HoldTlcSettledBeforeRelay", |s| {
            Ok(hold_pause.hit(&s.runtime).then_some(()))
        })?;
        self.coverage
            .record_fired("pause:HoldTlcSettledBeforeRelay", 1);
        self.runtime.crash(2);
        hold_pause.heal(&mut self.runtime);
        for _ in 0..4 {
            self.step()?;
        }
        self.runtime.restart(2);
        self.until(
            "probe4b payee 2 recovers and fulfills both same-hash MPP parts",
            |s| {
                let paid = s
                    .runtime
                    .store(2)
                    .ok()
                    .and_then(|st| st.get_invoice_status(&mpp_hash))
                    == Some(CkbInvoiceStatus::Paid);
                let ch_clear = [e12.channel, e12_b.channel].into_iter().all(|cid| {
                    s.runtime
                        .channel(1, &cid)
                        .is_some_and(|st| !st.any_tlc_pending())
                        && s.runtime
                            .channel(2, &cid)
                            .is_some_and(|st| !st.any_tlc_pending())
                });
                Ok((paid && ch_clear).then_some(()))
            },
        )?;
        let _ = e01;
        self.wait_payment_actor(1)?;
        self.coverage
            .hit("p0_hold_set_preimage_retained_across_crash");
        Ok(())
    }

    /// Probe 5 (`bug-2c039dcf`, `bug-811db5bc`):
    /// - Trampoline payment with mismatched inner/outer `hash_algorithm` must be rejected cleanly.
    /// - Trampoline payment `0 -> 1 -> 2` where upstream channel `0-1` is force-closed while
    ///   downstream `1 -> 2` settles must reconcile cleanly via watchtower preimage claim.
    fn probe_trampoline_hash_algo_and_upstream_close(&mut self) -> Result<()> {
        let e01 = self.public_edge(0, 1, FUNDING_AMOUNT, 0)?;
        let e12 = self.public_edge(1, 2, FUNDING_AMOUNT, 0)?;
        self.step()?;

        // Part A: Trampoline inner/outer hash_algorithm mismatch!
        // Build a valid trampoline invoice using CkbHash, capture an honest AddTlc from 0->1
        // carrying the valid trampoline onion, and inject a forged AddTlc with `Sha256` outer
        // hash_algorithm (mismatched with inner `CkbHash` trampoline payload).
        let mismatch_pre = Hash256::from([0x56; 32]);
        let mismatch_hash: Hash256 = HashAlgorithm::CkbHash.hash(mismatch_pre).into();
        let mismatch_amount = 300 * 100_000_000;
        let k2 = Privkey::from([3u8; 32]);
        let mismatch_inv = InvoiceBuilder::new(Currency::Fibd)
            .amount(Some(mismatch_amount))
            .payment_hash(mismatch_hash)
            .payee_pub_key(self.runtime.peers[2].into())
            .allow_trampoline_routing(true)
            .build_with_sign(|msg| SECP256K1.sign_ecdsa_recoverable(msg, &k2.0))?;
        let mut add_mismatch = self.runtime.request(2, |reply| {
            FiberActorCommand::AddInvoice(mismatch_inv.clone(), None, reply)
        })?;
        self.until("probe5a add trampoline invoice", |_| {
            receive(&mut add_mismatch)?.transpose().map_err(Into::into)
        })?;
        // Send a Sha256-mismatched trampoline AddTlc directly via wire injection to node 1
        // using a real trampoline onion built via a dry/captured hop or crafted payment:
        // First trigger a genuine trampoline payment so we can grab its real encrypted trampoline
        // onion packet from channel 0's offered TLC!
        let bh_add = Fault::BlackholePeer {
            from: 0,
            to: 1,
            matcher: FrameMatcher::channel(FrameKindFilter::AddTlc, e01.channel),
        }
        .inject(&mut self.runtime)?;
        let _ = self.pay(
            0,
            SendPaymentCommand {
                invoice: Some(mismatch_inv.to_string()),
                trampoline_hops: Some(vec![self.runtime.peers[1]]),
                max_fee_amount: Some(50 * 100_000_000),
                ..Default::default()
            },
        )?;
        let captured_onion = self.until("probe5a capture trampoline onion packet", |s| {
            Ok(s.runtime.channel(0, &e01.channel).and_then(|st| {
                st.tlc_state
                    .offered_tlcs
                    .tlcs
                    .iter()
                    .find(|t| t.payment_hash == mismatch_hash)
                    .and_then(|t| t.onion_packet.clone())
            }))
        })?;
        bh_add.heal(&mut self.runtime);
        // Cancel/fail that blocked first attempt by resetting link? Wait: once bh_add is healed,
        // wait until `mismatch_hash` reaches Received on 2, then cancel `mismatch_hash` cleanly first!
        self.runtime.reset_link(0, 1);
        self.until("probe5a baseline trampoline reaches Received on 2", |s| {
            Ok((s.runtime.store(2)?.get_invoice_status(&mismatch_hash)
                == Some(CkbInvoiceStatus::Received))
            .then_some(()))
        })?;
        let mut cancel_mismatch = self
            .runtime
            .request(2, |reply| {
                FiberActorCommand::CancelInvoice(mismatch_hash, reply)
            })?;
        self.until("probe5a cancel baseline trampoline invoice", |_| {
            receive(&mut cancel_mismatch)?
                .transpose()
                .map_err(Into::into)
        })?;
        self.until("probe5a baseline trampoline failed cleanly", |s| {
            Ok(
                (s.runtime.payment_status(0, mismatch_hash) == Some(PaymentStatus::Failed))
                    .then_some(()),
            )
        })?;
        self.wait_payment_actor(0)?;
        // Now inject an AddTlc with mismatched outer `HashAlgorithm::Sha256` carrying the
        // `CkbHash` trampoline onion packet (invalid/mismatched algorithm must never forward to 2!).
        let st1_before = self
            .runtime
            .channel(1, &e12.channel)
            .context("missing e12 state")?
            .tlc_state
            .offered_tlcs
            .next_tlc_id;
        let bad_tlc = FiberMessage::add_tlc(AddTlc {
            channel_id: e01.channel,
            tlc_id: 77_777,
            amount: mismatch_amount + 10 * 100_000_000,
            payment_hash: mismatch_hash,
            expiry: self
                .clock_ms()
                .saturating_add(DEFAULT_FINAL_TLC_EXPIRY_DELTA * 2),
            hash_algorithm: HashAlgorithm::Sha256,
            onion_packet: Some(captured_onion),
        });
        let inject_bad = Fault::FloodWire {
            from: 0,
            to: 1,
            actions: vec![InjectedWireAction::SendFrame(bad_tlc)],
            allow_malformed_disconnect: false,
        }
        .inject(&mut self.runtime)?;
        self.until("probe5a mismatched hash_algorithm AddTlc injected", |s| {
            Ok(inject_bad.hit(&s.runtime).then_some(()))
        })?;
        inject_bad.heal(&mut self.runtime);
        for _ in 0..8 {
            self.step()?;
        }
        let st1_after = self
            .runtime
            .channel(1, &e12.channel)
            .context("missing e12 state after mismatch")?
            .tlc_state
            .offered_tlcs
            .next_tlc_id;
        ensure!(
            st1_after == st1_before,
            "ORACLE VIOLATION: mismatched outer/inner hash_algorithm trampoline TLC forwarded downstream"
        );
        // Ensure e01 link recovers cleanly after rejecting the forged AddTlc.
        self.runtime.reset_link(0, 1);
        for _ in 0..4 {
            self.step()?;
        }
        self.until("probe5a link 0-1 reconnected", |s| {
            Ok(s.runtime.link(0, 1).then_some(()))
        })?;
        self.wait_online(0, 1, &e01.channel)?;
        self.coverage
            .hit("p0_trampoline_hash_algo_mismatch_rejected");

        // Part B: Upstream trampoline channel `0-1` force-closed while downstream `1->2` settles!
        let race_pre = Hash256::from([0x57; 32]);
        let race_hash: Hash256 = HashAlgorithm::CkbHash.hash(race_pre).into();
        let race_amount = 700 * 100_000_000;
        let race_inv = InvoiceBuilder::new(Currency::Fibd)
            .amount(Some(race_amount))
            .payment_hash(race_hash)
            .payee_pub_key(self.runtime.peers[2].into())
            .allow_trampoline_routing(true)
            .build_with_sign(|msg| SECP256K1.sign_ecdsa_recoverable(msg, &k2.0))?;
        let mut add_race = self.runtime.request(2, |reply| {
            FiberActorCommand::AddInvoice(race_inv.clone(), None, reply)
        })?;
        self.until("probe5b add trampoline hold invoice", |_| {
            receive(&mut add_race)?.transpose().map_err(Into::into)
        })?;
        let sent_race = self.pay(
            0,
            SendPaymentCommand {
                invoice: Some(race_inv.to_string()),
                trampoline_hops: Some(vec![self.runtime.peers[1]]),
                max_fee_amount: Some(50 * 100_000_000),
                ..Default::default()
            },
        )?;
        ensure!(sent_race == race_hash);
        self.until("probe5b trampoline hold TLC reaches payee 2", |s| {
            Ok((s.runtime.store(2)?.get_invoice_status(&race_hash)
                == Some(CkbInvoiceStatus::Received))
            .then_some(()))
        })?;
        // Force-close upstream channel 0-1 BEFORE payee 2 settles!
        let upstream_commit = self.confirm_force_close(e01.channel, 0, 1)?;
        // Now payee 2 settles downstream -> relay 1 receives preimage and must claim upstream on chain!
        let mut settle_race = self.runtime.request(2, |reply| {
            FiberActorCommand::SettleInvoice(race_hash, race_pre, reply)
        })?;
        self.until("probe5b payee 2 settles trampoline invoice", |_| {
            receive(&mut settle_race)?.transpose().map_err(Into::into)
        })?;
        self.advance_clock_past(self.clock_ms());
        let _ = self.finish_onchain_close([0, 1], e01.channel, upstream_commit)?;
        self.until(
            "probe5b upstream trampoline payment reconciles to Success",
            |s| {
                let ok0 = s.runtime.payment_status(0, race_hash) == Some(PaymentStatus::Success);
                let ok2 = s.runtime.store(2)?.get_invoice_status(&race_hash)
                    == Some(CkbInvoiceStatus::Paid);
                Ok((ok0 && ok2).then_some(()))
            },
        )?;
        self.wait_payment_actor(0)?;
        self.coverage
            .hit("p0_trampoline_upstream_force_close_settled");
        Ok(())
    }

    /// Probe 6 (`bug-270c850d`, `bug-7a61b748`, `90d078d3`):
    /// - Once a public channel is `ChannelReady` and has exchanged `AnnouncementSignatures`,
    ///   subsequent disconnects/restarts MUST NOT replay `AnnouncementSignatures`.
    /// - 5 parallel channels on `0-1` all reestablish cleanly after a node crash/restart.
    fn probe_announcement_signatures_no_replay_and_multi_reestablish(&mut self) -> Result<()> {
        let mut channels = Vec::with_capacity(5);
        for _ in 0..5 {
            let edge = self.public_edge(0, 1, FUNDING_AMOUNT, 0)?;
            channels.push(edge.channel);
        }
        // Wait briefly so initial AnnouncementSignatures have finished exchanging on all 5 channels.
        for _ in 0..15 {
            self.step()?;
        }
        let trace_len_before = self.runtime.trace.borrow().len();

        // Disconnect & reconnect twice, then crash & restart node 0!
        for _ in 0..2 {
            self.runtime.reset_link(0, 1);
            for ch in &channels {
                self.wait_online(0, 1, ch)?;
            }
        }
        self.runtime.crash(0);
        for _ in 0..4 {
            self.step()?;
        }
        self.runtime.restart(0);
        for ch in &channels {
            self.wait_online(0, 1, ch)?;
        }
        // Verify ZERO `AnnouncementSignatures` frames were replayed on already-ready channels!
        let replayed: Vec<String> = self.runtime.trace.borrow()[trace_len_before..]
            .iter()
            .filter(|line| line.contains("AnnouncementSignatures"))
            .cloned()
            .collect();
        ensure!(
            replayed.is_empty(),
            "ORACLE VIOLATION (bug-270c850d/7a61b748): AnnouncementSignatures replayed on ready channels: {replayed:?}"
        );
        // Verify all 5 channels are genuinely Online with zero pending TLCs.
        for ch in &channels {
            for node in [0, 1] {
                let st = self.runtime.channel(node, ch).with_context(|| {
                    format!("missing reestablished channel {ch} on {}", NAMES[node])
                })?;
                ensure!(
                    st.state == ChannelState::ChannelReady
                        && st.connectivity_state == ChannelConnectivityState::Online,
                    "channel {ch} on {} failed multi-channel reestablish: {:?}/{:?}",
                    NAMES[node],
                    st.state,
                    st.connectivity_state
                );
            }
        }
        self.coverage
            .hit("p0_announcement_signatures_no_replay_and_multi_reestablish");
        Ok(())
    }

    /// Probe 7 (`a1550c68` + `WatchtowerTxSent` dual-write crash):
    /// - Inject a mid-pagination CKB RPC timeout on page 2 (`get_transactions_next_page`), verify
    ///   watchtower aborts the scan without claiming partial results, then heals and settles.
    /// - Exercise `PausePoint::WatchtowerTxSent` (crash right after `send_transaction` succeeds
    ///   before held-cell/backoff tracking updates) and verify idempotent restart reconciliation!
    fn probe_watchtower_mid_pagination_error_and_tx_sent_crash(&mut self) -> Result<()> {
        let ch = self
            .open_between(0, 1, FUNDING_AMOUNT, 0, false, OpeningFault::None)?
            .channel;
        let funding = self
            .runtime
            .channel(0, &ch)
            .context("missing probe7 state")?
            .get_funding_transaction_outpoint()
            .context("missing probe7 funding outpoint")?;
        let pre = Hash256::from([0x59; 32]);
        let hash: Hash256 = HashAlgorithm::CkbHash.hash(pre).into();
        let amount = 400 * 100_000_000;
        let inv = self.create_public_hold_invoice(1, amount, hash)?;
        let reply = self.runtime.request(0, |reply| {
            FiberActorCommand::SendPaymentWithRouter(
                SendPaymentWithRouterCommand {
                    router: vec![RouterHop {
                        target: self.runtime.peers[1],
                        channel_outpoint: funding,
                        amount_received: amount,
                        incoming_tlc_expiry: DEFAULT_FINAL_TLC_EXPIRY_DELTA,
                    }],
                    keysend: None,
                    udt_type_script: None,
                    payment_hash: Some(hash),
                    invoice: Some(inv),
                    custom_records: None,
                    dry_run: false,
                },
                reply,
            )
        })?;
        let _ = self.reply("probe7 send hold payment", reply)?;
        self.until("probe7 payee receives TLC", |s| {
            Ok(
                (s.runtime.store(1)?.get_invoice_status(&hash) == Some(CkbInvoiceStatus::Received))
                    .then_some(()),
            )
        })?;

        let commitment = self.confirm_force_close(ch, 0, 1)?;
        let mut settle_reply = self.runtime.request(1, |reply| {
            FiberActorCommand::SettleInvoice(hash, pre, reply)
        })?;
        self.until("probe7 reveal preimage", |_| {
            receive(&mut settle_reply)?.transpose().map_err(Into::into)
        })?;
        self.advance_clock_past(self.clock_ms());

        // 1. Arm mid-pagination RPC error on page 2 (`get_transactions_next_page`, a1550c68)!
        // (At least 2 txs exist for the channel funding lock: funding tx + commitment tx.)
        let tower1 = self.tower(1)?.clone();
        let first_hit = self.runtime.tower_hits[1].len();
        self.coverage.arm("watchtower_mid_pagination_error");
        tower1.access.set_for(
            ChainEndpoint::Watchtower,
            "get_transactions_next_page",
            ChainFault::Timeout(Duration::from_millis(15)),
        );
        self.until(
            "probe7 watchtower hits mid-pagination page-2 timeout",
            |s| {
                if s.runtime.elapsed().as_millis().is_multiple_of(50) {
                    s.watchtower_check(1)?;
                }
                Ok(s.runtime.tower_hits[1][first_hit..]
                    .iter()
                    .any(|h| h.request == "get_transactions_next_page")
                    .then_some(()))
            },
        )?;
        ensure!(
            self.runtime.chain.commitment_spend(commitment).is_none(),
            "ORACLE VIOLATION (a1550c68): watchtower acted on partial page-1 results after page-2 RPC error"
        );
        self.coverage
            .record_fired("watchtower_mid_pagination_error", 1);
        tower1.access.set(ChainFault::Healthy);

        // 2. Arm `WatchtowerTxSent` dual-write pause: crash node 1 strictly AFTER its watchtower
        // broadcasts the settlement tx and BEFORE held-cell/backoff tracking updates!
        self.coverage.arm("pause:WatchtowerTxSent");
        let wt_pause = Fault::ProtocolPause {
            node: 1,
            channel: ch,
            point: ProtocolPoint::WatchtowerTxSent,
            preceding_hits: 0,
        }
        .inject(&mut self.runtime)?;
        self.until(
            "probe7 watchtower hits WatchtowerTxSent dual-write boundary",
            |s| {
                if s.runtime.elapsed().as_millis().is_multiple_of(50) {
                    s.watchtower_check(1)?;
                }
                Ok(wt_pause.hit(&s.runtime).then_some(()))
            },
        )?;
        self.coverage.record_fired("pause:WatchtowerTxSent", 1);
        self.runtime.crash(1);
        wt_pause.heal(&mut self.runtime);
        for _ in 0..4 {
            self.step()?;
        }
        self.runtime.restart(1);
        self.until("probe7 node 1 watchtower restarts", |s| {
            Ok(s.tower(1)?.actor.borrow().is_some().then_some(()))
        })?;
        let _ = self.finish_onchain_close([0, 1], ch, commitment)?;
        self.until(
            "probe7 payment settles cleanly after mid-pagination + WatchtowerTxSent crash",
            |s| {
                let ok0 = s.runtime.payment_status(0, hash) == Some(PaymentStatus::Success);
                let ok1 =
                    s.runtime.store(1)?.get_invoice_status(&hash) == Some(CkbInvoiceStatus::Paid);
                Ok((ok0 && ok1).then_some(()))
            },
        )?;
        self.wait_payment_actor(0)?;
        self.coverage
            .hit("p0_watchtower_mid_pagination_and_tx_sent_crash");
        Ok(())
    }

    fn create_public_invoice(
        &mut self,
        payee: usize,
        amount: u128,
        preimage: Hash256,
    ) -> Result<String> {
        let key = Privkey::from([(payee + 1) as u8; 32]);
        let invoice = InvoiceBuilder::new(Currency::Fibd)
            .amount(Some(amount))
            .payment_preimage(preimage)
            .payee_pub_key(self.runtime.peers[payee].into())
            .build_with_sign(|msg| SECP256K1.sign_ecdsa_recoverable(msg, &key.0))?;
        let encoded = invoice.to_string();
        let mut reply = self.runtime.request(payee, |reply| {
            FiberActorCommand::AddInvoice(invoice, Some(preimage), reply)
        })?;
        self.until("add public invoice", |_| {
            receive(&mut reply)?.transpose().map_err(Into::into)
        })?;
        Ok(encoded)
    }
}
