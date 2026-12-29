use anyhow::{ensure, Context, Result};
use ckb_types::packed::Script;
use fnn::fiber::network::{AcceptChannelCommand, OpenChannelCommand};
use fnn::fiber::payment::SendPaymentCommand;
use fnn::fiber::{
    ChannelConnectivityState, ChannelState, FiberActorCommand, Hash256, PaymentStatus, Privkey,
};
use fnn::fiber_types::HashAlgorithm;
use fnn::invoice::{CkbInvoiceStatus, Currency, InvoiceBuilder, InvoiceStore};
use fnn::simulation;
use rand::{rngs::StdRng, Rng, SeedableRng};
use secp256k1::SECP256K1;

use crate::host::NAMES;

use super::faults::{Fault, ProtocolPoint};
use super::{receive, Driver};

const UDT_FUNDING_AMOUNT: u128 = 100_000;
const UDT_RELAY_FEE_PPM: u128 = 1_000;

pub(super) struct UdtChannel {
    pub(super) sender: usize,
    pub(super) receiver: usize,
    pub(super) channel: Hash256,
    pub(super) before: [u128; 2],
}

pub(super) struct UdtSummary {
    pub(super) channels: usize,
    pub(super) succeeded: usize,
    pub(super) cancelled: usize,
}

impl Driver {
    /// Standalone deterministic UDT multi-hop fixture on a 3-node chain `A - B - C`:
    /// runs bidirectional multi-hop UDT payments + relay crash + hold cancel, then exercises
    /// UDT channel force-close with an in-flight held UDT TLC settled on-chain by watchtowers
    /// (verifying exact UDT payout conservation and terminal sweeps).
    pub(super) fn udt_multihop(&mut self, seed: u64) -> Result<()> {
        self.start_all_watchtowers(3)?;
        let summary = self.run_udt_multihop_workload_inner(seed, [0, 1, 2], true, false)?;
        ensure!(
            summary.channels == 2 && summary.succeeded >= 2 && summary.cancelled == 1,
            "unexpected UDT multihop summary: channels={} succeeded={} cancelled={}",
            summary.channels,
            summary.succeeded,
            summary.cancelled
        );
        self.udt_force_close_watchtower_settlement_on(seed, 0, 1)?;
        Ok(())
    }

    /// Force-close a live UDT channel with an in-flight held UDT TLC, reveal the preimage,
    /// settle via built-in watchtowers (running real RISC-V SimpleUDT verification in ckb-vm),
    /// and verify exact UDT token balance conservation on chain.
    fn udt_force_close_watchtower_settlement_on(
        &mut self,
        seed: u64,
        sender: usize,
        receiver: usize,
    ) -> Result<()> {
        let udt_script = fnn::ckb::contracts::get_script_by_contract(
            fnn::ckb::contracts::Contract::SimpleUDT,
            &[31u8; 32],
        );
        let ch =
            self.open_udt_channel(sender, receiver, UDT_FUNDING_AMOUNT, 0, udt_script.clone())?;
        self.step()?;

        let udt_pay_amount: u128 = 12_500;
        let mut rng = StdRng::seed_from_u64(seed ^ 0x7564_745f_6663_0001);
        let preimage = Hash256::from(rng.random::<[u8; 32]>());
        let payment_hash: Hash256 = HashAlgorithm::CkbHash.hash(preimage).into();
        let inv = self.add_udt_invoice(
            receiver,
            udt_pay_amount,
            preimage,
            false,
            udt_script.clone(),
        )?;

        let sent = self.pay(
            sender,
            SendPaymentCommand {
                invoice: Some(inv),
                max_fee_rate: Some(20_000),
                ..Default::default()
            },
        )?;
        ensure!(sent == payment_hash);
        self.until("UDT held TLC reaches Received on payee", |s| {
            Ok(
                (s.runtime.store(receiver)?.get_invoice_status(&payment_hash)
                    == Some(CkbInvoiceStatus::Received))
                .then_some(()),
            )
        })?;

        let shared_tower = self.is_shared_external_watchtower();
        let lock_shared =
            crate::chain::SimulatedChain::wallet_lock_script(Privkey::from([0x57; 32]));
        let lock_sender = crate::chain::SimulatedChain::wallet_lock_script(Privkey::from(
            [(sender + 1) as u8; 32],
        ));
        let lock_receiver = crate::chain::SimulatedChain::wallet_lock_script(Privkey::from(
            [(receiver + 1) as u8; 32],
        ));
        let udt_before_shared = self
            .runtime
            .chain
            .lock_udt_balance(&lock_shared, &udt_script);
        let udt_before_sender = self
            .runtime
            .chain
            .lock_udt_balance(&lock_sender, &udt_script);
        let udt_before_receiver = self
            .runtime
            .chain
            .lock_udt_balance(&lock_receiver, &udt_script);
        let expected_udt_sender = ch.before[0] - udt_pay_amount;
        let expected_udt_receiver = ch.before[1] + udt_pay_amount;

        // Force-close while UDT TLC is in flight, then reveal preimage so watchtower claims it!
        let commitment = self.confirm_force_close(ch.channel, sender, receiver)?;
        let mut settle_reply = self.runtime.request(receiver, |reply| {
            FiberActorCommand::SettleInvoice(payment_hash, preimage, reply)
        })?;
        self.until("reveal UDT preimage on payee", |_| {
            receive(&mut settle_reply)?.transpose().map_err(Into::into)
        })?;
        self.advance_clock_past(self.clock_ms());
        let spend = self.finish_onchain_close([sender, receiver], ch.channel, commitment)?;

        self.until("UDT on-chain payment reconciles on both endpoints", |s| {
            let ok_sender =
                s.runtime.payment_status(sender, payment_hash) == Some(PaymentStatus::Success);
            let ok_receiver = s.runtime.store(receiver)?.get_invoice_status(&payment_hash)
                == Some(CkbInvoiceStatus::Paid);
            Ok((ok_sender && ok_receiver).then_some(()))
        })?;
        self.wait_payment_actor(sender)?;

        let payouts_log = if shared_tower {
            let udt_after_shared = self
                .runtime
                .chain
                .lock_udt_balance(&lock_shared, &udt_script);
            let delta_udt_shared = udt_after_shared.saturating_sub(udt_before_shared);
            let expected_total = expected_udt_sender + expected_udt_receiver;
            if delta_udt_shared != expected_total {
                self.coverage
                    .record_never_violation("never:balance_conservation_violation");
                anyhow::bail!(
                    "UDT on-chain force-close shared watchtower conservation violation on {}: actual={delta_udt_shared} expected={expected_total}",
                    ch.channel
                );
            }
            format!("[shared={delta_udt_shared}]")
        } else {
            let udt_after_sender = self
                .runtime
                .chain
                .lock_udt_balance(&lock_sender, &udt_script);
            let udt_after_receiver = self
                .runtime
                .chain
                .lock_udt_balance(&lock_receiver, &udt_script);
            let delta_udt_sender = udt_after_sender.saturating_sub(udt_before_sender);
            let delta_udt_receiver = udt_after_receiver.saturating_sub(udt_before_receiver);
            if delta_udt_sender != expected_udt_sender
                || delta_udt_receiver != expected_udt_receiver
            {
                self.coverage
                    .record_never_violation("never:balance_conservation_violation");
                anyhow::bail!(
                    "UDT on-chain force-close conservation violation on {}: actual=[{delta_udt_sender}, {delta_udt_receiver}] expected=[{expected_udt_sender}, {expected_udt_receiver}]",
                    ch.channel
                );
            }
            format!("[{delta_udt_sender}, {delta_udt_receiver}]")
        };
        for node in [sender, receiver] {
            let store = self.runtime.store(node)?;
            simulation::verify_payment_hash_index(&store).map_err(|err| {
                anyhow::anyhow!("{} UDT force-close payment-hash index: {err}", NAMES[node])
            })?;
        }
        self.coverage.hit("udt_force_close_watchtower_settled");
        self.runtime.note(format_args!(
            "UDT force-close watchtower settled {}-{} channel={} commitment={commitment} spend={spend} payouts={payouts_log}",
            NAMES[sender], NAMES[receiver], ch.channel
        ));
        Ok(())
    }

    /// Open a 2-hop `SimpleUDT` channel chain `sender - relay - receiver`, hold a 2-hop
    /// UDT TLC in flight across both hops, force-close the downstream channel `relay - receiver`,
    /// trigger a 1-block shallow reorg on the commitment tx and re-confirm it on a higher block,
    /// reveal the preimage on `receiver`, settle the downstream UDT commitment via watchtower
    /// (executing real RISC-V `SimpleUDT` verification in ckb-vm), and verify upstream preimage
    /// relay, exact upstream UDT balance shift, exact downstream on-chain UDT conservation, and
    /// payment-hash index integrity across all three nodes.
    fn udt_multihop_force_close_reorg_on(
        &mut self,
        seed: u64,
        sender: usize,
        relay: usize,
        receiver: usize,
    ) -> Result<()> {
        let udt_script = fnn::ckb::contracts::get_script_by_contract(
            fnn::ckb::contracts::Contract::SimpleUDT,
            &[0x2au8; 32],
        );
        let ch_up =
            self.open_udt_channel(sender, relay, UDT_FUNDING_AMOUNT, 0, udt_script.clone())?;
        let ch_down = self.open_udt_channel(
            relay,
            receiver,
            UDT_FUNDING_AMOUNT,
            UDT_RELAY_FEE_PPM,
            udt_script.clone(),
        )?;
        self.wait_udt_route_visible(sender, &[&ch_up, &ch_down])?;
        self.step()?;

        let udt_pay_amount: u128 = 12_500;
        let expected_fee = (udt_pay_amount * UDT_RELAY_FEE_PPM).div_ceil(1_000_000);
        let mut rng = StdRng::seed_from_u64(seed ^ 0x7564_745f_6d68_6663);
        let preimage = Hash256::from(rng.random::<[u8; 32]>());
        let payment_hash: Hash256 = HashAlgorithm::CkbHash.hash(preimage).into();
        let inv = self.add_udt_invoice(
            receiver,
            udt_pay_amount,
            preimage,
            false,
            udt_script.clone(),
        )?;

        let sent = self.pay(
            sender,
            SendPaymentCommand {
                invoice: Some(inv),
                max_fee_rate: Some(20_000),
                ..Default::default()
            },
        )?;
        ensure!(sent == payment_hash);
        self.until(
            "2-hop UDT held TLC reaches Received with active TLCs on both hops",
            |s| {
                let received = s.runtime.store(receiver)?.get_invoice_status(&payment_hash)
                    == Some(CkbInvoiceStatus::Received);
                if !received {
                    return Ok(None);
                }
                let up_ready = [sender, relay].into_iter().all(|node| {
                    s.runtime.channel(node, &ch_up.channel).is_some_and(|st| {
                        !st.tlc_state.waiting_ack
                            && st
                                .tlc_state
                                .all_tlcs()
                                .any(|tlc| tlc.payment_hash == payment_hash)
                    })
                });
                let down_ready = [relay, receiver].into_iter().all(|node| {
                    s.runtime.channel(node, &ch_down.channel).is_some_and(|st| {
                        !st.tlc_state.waiting_ack
                            && st
                                .tlc_state
                                .all_tlcs()
                                .any(|tlc| tlc.payment_hash == payment_hash)
                    })
                });
                Ok((up_ready && down_ready).then_some(()))
            },
        )?;
        self.drain_external_watchtowers()?;

        let shared_tower = self.is_shared_external_watchtower();
        let lock_shared =
            crate::chain::SimulatedChain::wallet_lock_script(Privkey::from([0x57; 32]));
        let lock_relay = crate::chain::SimulatedChain::wallet_lock_script(Privkey::from(
            [(relay + 1) as u8; 32],
        ));
        let lock_receiver = crate::chain::SimulatedChain::wallet_lock_script(Privkey::from(
            [(receiver + 1) as u8; 32],
        ));
        let udt_before_shared = self
            .runtime
            .chain
            .lock_udt_balance(&lock_shared, &udt_script);
        let udt_before_relay = self
            .runtime
            .chain
            .lock_udt_balance(&lock_relay, &udt_script);
        let udt_before_receiver = self
            .runtime
            .chain
            .lock_udt_balance(&lock_receiver, &udt_script);
        let expected_udt_relay = ch_down.before[0] - udt_pay_amount;
        let expected_udt_receiver = ch_down.before[1] + udt_pay_amount;

        // Force-close downstream channel `relay - receiver` while the 2-hop UDT TLC is in flight.
        let commitment = self.confirm_force_close(ch_down.channel, relay, receiver)?;
        let first_block = match self.runtime.chain.tx_status(commitment) {
            Some(ckb_types::core::tx_pool::TxStatus::Committed(block_num, ..)) => block_num,
            other => anyhow::bail!(
                "expected UDT multihop commitment {commitment} to be Committed, got {other:?}"
            ),
        };

        // 1-block shallow reorg: roll commitment back to Pending, let nodes observe, then re-mine
        // on a strictly higher canonical block.
        let reorged = self.runtime.chain.reorg_committed_tx(commitment);
        ensure!(
            reorged,
            "failed to 1-block reorg UDT multihop commitment tx {commitment}"
        );
        for _ in 0..3 {
            self.step()?;
        }
        self.advance_clock_by(10_000);
        let _ = self.runtime.chain.propose_staged_tx(commitment);
        self.runtime
            .chain
            .commit_staged_tx(commitment)
            .map_err(|err| {
                anyhow::anyhow!(
                    "re-confirm UDT multihop commitment {commitment} after reorg: {err}"
                )
            })?;
        let remined_block = match self.runtime.chain.tx_status(commitment) {
            Some(ckb_types::core::tx_pool::TxStatus::Committed(block_num, ..)) => block_num,
            other => anyhow::bail!(
                "expected re-mined UDT multihop commitment {commitment} to be Committed, got {other:?}"
            ),
        };
        ensure!(
            remined_block > first_block,
            "UDT multihop commitment {commitment} was not re-mined on a higher block: first={first_block} remined={remined_block}"
        );

        // Reveal preimage on receiver, advance past commitment delay, and settle downstream via watchtower.
        let mut settle_reply = self.runtime.request(receiver, |reply| {
            FiberActorCommand::SettleInvoice(payment_hash, preimage, reply)
        })?;
        self.until("reveal 2-hop UDT preimage on receiver", |_| {
            receive(&mut settle_reply)?.transpose().map_err(Into::into)
        })?;
        self.drain_external_watchtowers()?;
        self.advance_clock_past(self.clock_ms());
        let spend = self.finish_onchain_close([relay, receiver], ch_down.channel, commitment)?;

        // Verify upstream preimage relay and end-to-end payment reconciliation.
        self.until(
            "2-hop UDT payment reconciles upstream after downstream force-close reorg",
            |s| {
                if s.runtime.elapsed().as_millis().is_multiple_of(50) {
                    s.scan_onchain([relay, receiver])?;
                }
                let ok_sender =
                    s.runtime.payment_status(sender, payment_hash) == Some(PaymentStatus::Success);
                let ok_receiver = s.runtime.store(receiver)?.get_invoice_status(&payment_hash)
                    == Some(CkbInvoiceStatus::Paid);
                Ok((ok_sender && ok_receiver).then_some(()))
            },
        )?;
        self.wait_udt_channels_drained(&[&ch_up])?;
        self.wait_payment_actor(sender)?;

        // Verify upstream channel `sender - relay` stayed healthy with exact UDT balance shift.
        let expected_up_debit = udt_pay_amount + expected_fee;
        let expected_up_sender = ch_up.before[0] - expected_up_debit;
        let expected_up_relay = ch_up.before[1] + expected_up_debit;
        let s_up_sender = self
            .runtime
            .channel(sender, &ch_up.channel)
            .context("missing upstream UDT sender state after downstream force-close")?;
        let s_up_relay = self
            .runtime
            .channel(relay, &ch_up.channel)
            .context("missing upstream UDT relay state after downstream force-close")?;
        ensure!(
            s_up_sender.get_local_balance() == expected_up_sender
                && s_up_sender.get_remote_balance() == expected_up_relay
                && s_up_relay.get_local_balance() == expected_up_relay
                && s_up_relay.get_remote_balance() == expected_up_sender,
            "upstream UDT balance mismatch on {}: sender=[{}, {}] relay=[{}, {}] expected=[{expected_up_sender}, {expected_up_relay}]",
            ch_up.channel,
            s_up_sender.get_local_balance(),
            s_up_sender.get_remote_balance(),
            s_up_relay.get_remote_balance(),
            s_up_relay.get_local_balance(),
        );

        // Verify exact on-chain SimpleUDT conservation on the force-closed downstream channel.
        let payouts_log = if shared_tower {
            let udt_after_shared = self
                .runtime
                .chain
                .lock_udt_balance(&lock_shared, &udt_script);
            let expected_total = expected_udt_relay + expected_udt_receiver;
            let Some(delta_udt_shared) = udt_after_shared.checked_sub(udt_before_shared) else {
                self.coverage
                    .record_never_violation("never:balance_conservation_violation");
                anyhow::bail!(
                    "2-hop UDT force-close reorg shared watchtower balance decreased on {}: before={udt_before_shared} after={udt_after_shared}",
                    ch_down.channel
                );
            };
            if delta_udt_shared != expected_total {
                self.coverage
                    .record_never_violation("never:balance_conservation_violation");
                anyhow::bail!(
                    "2-hop UDT force-close reorg shared watchtower conservation violation on {}: actual={delta_udt_shared} expected={expected_total}",
                    ch_down.channel
                );
            }
            format!("[shared={delta_udt_shared}]")
        } else {
            let udt_after_relay = self
                .runtime
                .chain
                .lock_udt_balance(&lock_relay, &udt_script);
            let udt_after_receiver = self
                .runtime
                .chain
                .lock_udt_balance(&lock_receiver, &udt_script);
            let (Some(delta_udt_relay), Some(delta_udt_receiver)) = (
                udt_after_relay.checked_sub(udt_before_relay),
                udt_after_receiver.checked_sub(udt_before_receiver),
            ) else {
                self.coverage
                    .record_never_violation("never:balance_conservation_violation");
                anyhow::bail!(
                    "2-hop UDT force-close reorg balance decreased on {}: relay=({udt_before_relay}->{udt_after_relay}) receiver=({udt_before_receiver}->{udt_after_receiver})",
                    ch_down.channel
                );
            };
            if delta_udt_relay != expected_udt_relay || delta_udt_receiver != expected_udt_receiver
            {
                self.coverage
                    .record_never_violation("never:balance_conservation_violation");
                anyhow::bail!(
                    "2-hop UDT force-close reorg conservation violation on {}: actual=[{delta_udt_relay}, {delta_udt_receiver}] expected=[{expected_udt_relay}, {expected_udt_receiver}]",
                    ch_down.channel
                );
            }
            format!("[{delta_udt_relay}, {delta_udt_receiver}]")
        };

        for node in [sender, relay, receiver] {
            let store = self.runtime.store(node)?;
            simulation::verify_payment_hash_index(&store).map_err(|err| {
                anyhow::anyhow!(
                    "{} 2-hop UDT force-close reorg payment-hash index: {err}",
                    NAMES[node]
                )
            })?;
        }
        self.coverage.hit("udt_multihop_force_close_reorg_settled");
        self.runtime.note(format_args!(
            "UDT multihop force-close reorg settled {}-{}-{} up={} down={} commitment={commitment}@{first_block}->{remined_block} spend={spend} payouts={payouts_log}",
            NAMES[sender], NAMES[relay], NAMES[receiver], ch_up.channel, ch_down.channel
        ));
        Ok(())
    }

    /// Open a 2-hop public UDT channel chain `a - relay - dst` using `Script::default()` (the
    /// mock UDT type script registered in `MockContext`), execute bidirectional multi-hop UDT
    /// payments with a relay crash at `ForwardFulfill` and a hold-invoice cancellation, and
    /// verify exact UDT balance conservation and payment-hash index integrity. On ~33% of seeds
    /// (domain-separated), also executes a 1-hop `SimpleUDT` force-close + watchtower settlement,
    /// and on ~33% of seeds executes a 2-hop `SimpleUDT` force-close + 1-block shallow reorg +
    /// watchtower settlement + upstream preimage relay.
    pub(super) fn run_udt_multihop_workload(
        &mut self,
        seed: u64,
        nodes: [usize; 3],
        inject_faults: bool,
    ) -> Result<UdtSummary> {
        self.run_udt_multihop_workload_inner(seed, nodes, inject_faults, true)
    }

    fn run_udt_multihop_workload_inner(
        &mut self,
        seed: u64,
        nodes: [usize; 3],
        inject_faults: bool,
        seeded_force_close: bool,
    ) -> Result<UdtSummary> {
        let [a, relay, dst] = nodes;
        let udt_script = fnn::ckb::contracts::get_script_by_contract(
            fnn::ckb::contracts::Contract::SimpleUDT,
            &[0x11; 32],
        );
        let ch_ab = self.open_udt_channel(a, relay, UDT_FUNDING_AMOUNT, 0, udt_script.clone())?;
        let ch_bd = self.open_udt_channel(
            relay,
            dst,
            UDT_FUNDING_AMOUNT,
            UDT_RELAY_FEE_PPM,
            udt_script.clone(),
        )?;
        self.wait_udt_route_visible(a, &[&ch_ab, &ch_bd])?;
        self.step()?;
        self.coverage.add("udt_channels", 2);

        let mut rng = StdRng::seed_from_u64(seed ^ 0x7564_745f_6473_7401);
        let mut net_ab: i128 = 0;
        let mut net_bd: i128 = 0;
        let mut succeeded = 0usize;
        let mut cancelled = 0usize;
        let mut udt_hw: [[(u64, u64, u64, u64); 2]; 2] = [[(0, 0, 0, 0); 2]; 2];
        let check_udt_monotonicity = |driver: &Driver,
                                      hw: &mut [[(u64, u64, u64, u64); 2]; 2]|
         -> Result<()> {
            for (ci, ch) in [&ch_ab, &ch_bd].into_iter().enumerate() {
                for (si, node) in [ch.sender, ch.receiver].into_iter().enumerate() {
                    if let Some(st) = driver.runtime.channel(node, &ch.channel) {
                        let cn = st.get_current_commitment_numbers();
                        let next_off = st.tlc_state.offered_tlcs.next_tlc_id;
                        let next_rec = st.tlc_state.received_tlcs.next_tlc_id;
                        let prev = hw[ci][si];
                        if !(cn.local >= prev.0
                            && cn.remote >= prev.1
                            && next_off >= prev.2
                            && next_rec >= prev.3)
                        {
                            driver
                                .coverage
                                .record_never_violation("never:monotonicity_regression");
                            anyhow::bail!(
                                "UDT monotonicity regression on {} node {}: prev={prev:?} now=({},{},{next_off},{next_rec})",
                                ch.channel,
                                NAMES[node],
                                cn.local,
                                cn.remote
                            );
                        }
                        hw[ci][si] = (cn.local, cn.remote, next_off, next_rec);
                    }
                }
            }
            Ok(())
        };
        check_udt_monotonicity(self, &mut udt_hw)?;

        // 1. Forward multi-hop UDT payment A -> relay -> dst, crashing `relay` at ForwardFulfill!
        let fwd_amount: u128 = 10_000;
        let fwd_pre = Hash256::from(rng.random::<[u8; 32]>());
        let fwd_inv = self.add_udt_invoice(dst, fwd_amount, fwd_pre, true, udt_script.clone())?;
        let fwd_hash: Hash256 = HashAlgorithm::CkbHash.hash(fwd_pre).into();

        let cut = if inject_faults {
            Some(
                Fault::ProtocolPause {
                    node: relay,
                    channel: ch_bd.channel,
                    point: ProtocolPoint::ForwardFulfill,
                    preceding_hits: 0,
                }
                .inject(&mut self.runtime)?,
            )
        } else {
            None
        };

        let sent = self.pay(
            a,
            SendPaymentCommand {
                invoice: Some(fwd_inv),
                max_fee_rate: Some(20_000),
                ..Default::default()
            },
        )?;
        ensure!(sent == fwd_hash);

        if let Some(cut) = cut {
            self.until("UDT relay reaches ForwardFulfill pause", |s| {
                Ok(cut.hit(&s.runtime).then_some(()))
            })?;
            ensure!(
                self.runtime.payment_status(a, fwd_hash) != Some(PaymentStatus::Success),
                "UDT payer observed success before relay crash"
            );
            let crash = Fault::Crash(relay).inject(&mut self.runtime)?;
            cut.heal(&mut self.runtime);
            for _ in 0..5 {
                self.step()?;
            }
            crash.heal(&mut self.runtime);
        }

        self.until("forward UDT multi-hop payment succeeds", |s| {
            let paid = s.runtime.nodes.borrow()[dst]
                .node
                .as_ref()
                .and_then(|n| n.store.get_invoice_status(&fwd_hash))
                == Some(CkbInvoiceStatus::Paid);
            Ok(
                (paid && s.runtime.payment_status(a, fwd_hash) == Some(PaymentStatus::Success))
                    .then_some(()),
            )
        })?;
        self.wait_udt_channels_drained(&[&ch_ab, &ch_bd])?;
        self.wait_payment_actor(a)?;
        check_udt_monotonicity(self, &mut udt_hw)?;
        let expected_fwd_fee = (fwd_amount * UDT_RELAY_FEE_PPM).div_ceil(1_000_000);
        let expected_fwd_debit = (fwd_amount + expected_fwd_fee) as i128;
        let actual_fwd_debit = self.udt_channel_delta(&ch_ab, net_ab)?;
        ensure!(
            actual_fwd_debit == expected_fwd_debit,
            "UDT forward payment A->relay exact fee conservation failed: expected={expected_fwd_debit} (amount={fwd_amount} + fee={expected_fwd_fee}), actual={actual_fwd_debit}"
        );
        net_ab += expected_fwd_debit;
        net_bd += fwd_amount as i128;
        succeeded += 1;
        self.coverage.hit("udt_payments");

        // 2. Reverse multi-hop UDT payment dst -> relay -> A (validates reverse routing & exact UDT fees).
        let rev_amount: u128 = 6_000;
        let rev_pre = Hash256::from(rng.random::<[u8; 32]>());
        let rev_inv = self.add_udt_invoice(a, rev_amount, rev_pre, true, udt_script.clone())?;
        let rev_hash: Hash256 = HashAlgorithm::CkbHash.hash(rev_pre).into();
        let sent_rev = self.pay(
            dst,
            SendPaymentCommand {
                invoice: Some(rev_inv),
                max_fee_rate: Some(20_000),
                ..Default::default()
            },
        )?;
        ensure!(sent_rev == rev_hash);
        self.until("reverse UDT multi-hop payment succeeds", |s| {
            let paid = s.runtime.nodes.borrow()[a]
                .node
                .as_ref()
                .and_then(|n| n.store.get_invoice_status(&rev_hash))
                == Some(CkbInvoiceStatus::Paid);
            Ok(
                (paid && s.runtime.payment_status(dst, rev_hash) == Some(PaymentStatus::Success))
                    .then_some(()),
            )
        })?;
        self.wait_udt_channels_drained(&[&ch_ab, &ch_bd])?;
        self.wait_payment_actor(dst)?;
        check_udt_monotonicity(self, &mut udt_hw)?;
        // ch_ab was opened with fee = 0 ppm in both directions, so reverse relay fee is exactly 0.
        let expected_rev_debit = -(rev_amount as i128);
        let actual_rev_debit = self.udt_channel_delta(&ch_bd, net_bd)?;
        ensure!(
            actual_rev_debit == expected_rev_debit,
            "UDT reverse payment dst->relay exact fee conservation failed: expected={expected_rev_debit}, actual={actual_rev_debit}"
        );
        net_ab -= rev_amount as i128;
        net_bd += expected_rev_debit;
        succeeded += 1;
        self.coverage.hit("udt_payments");

        // 3. Multi-hop UDT hold invoice cancelled by receiver -> must refund exact UDT balances!
        let cancel_amount: u128 = 4_000;
        let cancel_pre = Hash256::from(rng.random::<[u8; 32]>());
        let cancel_inv = self.add_udt_invoice(dst, cancel_amount, cancel_pre, false, udt_script)?;
        let cancel_hash: Hash256 = HashAlgorithm::CkbHash.hash(cancel_pre).into();
        let sent_cancel = self.pay(
            a,
            SendPaymentCommand {
                invoice: Some(cancel_inv),
                max_fee_rate: Some(20_000),
                ..Default::default()
            },
        )?;
        ensure!(sent_cancel == cancel_hash);
        self.until("UDT hold invoice reaches Received on dst", |s| {
            Ok((s.runtime.store(dst)?.get_invoice_status(&cancel_hash)
                == Some(CkbInvoiceStatus::Received))
            .then_some(()))
        })?;
        let mut cancel_reply = self.runtime.request(dst, |reply| {
            FiberActorCommand::CancelInvoice(cancel_hash, reply)
        })?;
        self.until("dst cancels UDT hold invoice", |_| {
            receive(&mut cancel_reply)?.transpose().map_err(Into::into)
        })?;
        self.until("cancelled UDT multi-hop payment fails cleanly", |s| {
            Ok(
                (s.runtime.payment_status(a, cancel_hash) == Some(PaymentStatus::Failed))
                    .then_some(()),
            )
        })?;
        self.wait_udt_channels_drained(&[&ch_ab, &ch_bd])?;
        self.wait_payment_actor(a)?;
        check_udt_monotonicity(self, &mut udt_hw)?;
        cancelled += 1;
        self.coverage.hit("udt_payments");

        // Strict UDT balance conservation & payment-hash index audit.
        for (ch, expected_net) in [(&ch_ab, net_ab), (&ch_bd, net_bd)] {
            let s_a = self
                .runtime
                .channel(ch.sender, &ch.channel)
                .context("missing UDT sender state")?;
            let s_b = self
                .runtime
                .channel(ch.receiver, &ch.channel)
                .context("missing UDT receiver state")?;
            let expected_sender = (ch.before[0] as i128 - expected_net) as u128;
            let expected_receiver = (ch.before[1] as i128 + expected_net) as u128;
            ensure!(
                s_a.get_local_balance() == expected_sender
                    && s_a.get_remote_balance() == expected_receiver
                    && s_b.get_local_balance() == expected_receiver
                    && s_b.get_remote_balance() == expected_sender,
                "UDT balance mismatch on {}: a=[{}, {}] b=[{}, {}] expected=[{expected_sender}, {expected_receiver}]",
                ch.channel,
                s_a.get_local_balance(),
                s_a.get_remote_balance(),
                s_b.get_remote_balance(),
                s_b.get_local_balance(),
            );
            ensure!(
                !s_a.any_tlc_pending() && !s_b.any_tlc_pending(),
                "UDT channel {} has pending TLCs",
                ch.channel
            );
            let cn_a = s_a.get_current_commitment_numbers();
            let cn_b = s_b.get_current_commitment_numbers();
            ensure!(
                cn_a.local == cn_b.remote && cn_a.remote == cn_b.local,
                "UDT channel {} commitment numbers diverged: a={cn_a:?} b={cn_b:?}",
                ch.channel
            );
            ensure!(
                s_a.tlc_state.offered_tlcs.next_tlc_id == s_b.tlc_state.received_tlcs.next_tlc_id
                    && s_b.tlc_state.offered_tlcs.next_tlc_id
                        == s_a.tlc_state.received_tlcs.next_tlc_id,
                "UDT channel {} TLC cursor mismatch",
                ch.channel
            );
        }
        crate::oracle::ConsistencyOracle::audit(
            &self.runtime,
            &[
                (
                    crate::oracle::Endpoint::Public(a),
                    crate::oracle::Endpoint::Public(dst),
                    fwd_hash,
                ),
                (
                    crate::oracle::Endpoint::Public(dst),
                    crate::oracle::Endpoint::Public(a),
                    rev_hash,
                ),
                (
                    crate::oracle::Endpoint::Public(a),
                    crate::oracle::Endpoint::Public(dst),
                    cancel_hash,
                ),
            ],
            &[],
        )?;
        for node in nodes {
            let store = self.runtime.store(node)?;
            simulation::verify_payment_hash_index(&store)
                .map_err(|err| anyhow::anyhow!("{} UDT payment-hash index: {err}", NAMES[node]))?;
        }
        if seeded_force_close && inject_faults {
            let mut fc_rng = StdRng::seed_from_u64(seed ^ 0x7564_745f_6663_7365);
            match fc_rng.random_range(0..4u8) {
                0 => {
                    self.udt_force_close_watchtower_settlement_on(seed ^ 0x5345_4544, a, relay)?;
                    self.udt_coop_shutdown_on(&ch_ab)?;
                }
                1 => {
                    self.udt_multihop_force_close_reorg_on(seed ^ 0x5345_4545, a, relay, dst)?;
                    self.udt_coop_shutdown_on(&ch_ab)?;
                }
                2 => {
                    // Breach on `(a, b)` is deferred to end of `random`; also exercise coop close
                    // on the second hop `&ch_bd` now so every seed runs 2 UDT close variants.
                    self.udt_coop_shutdown_on(&ch_bd)?;
                }
                _ => {
                    self.udt_coop_shutdown_on(&ch_ab)?;
                    self.udt_force_close_watchtower_settlement_on(seed ^ 0x5345_4546, a, relay)?;
                }
            }
        }
        self.runtime.note(format_args!(
            "UDT multihop reconciled {}-{}-{} channels=2 succeeded={succeeded} cancelled={cancelled}",
            NAMES[a], NAMES[relay], NAMES[dst]
        ));
        Ok(UdtSummary {
            channels: 2,
            succeeded,
            cancelled,
        })
    }

    pub(super) fn udt_revoked_commitment_breach_on(
        &mut self,
        seed: u64,
        cheater: usize,
        victim: usize,
    ) -> Result<()> {
        let udt_script = fnn::ckb::contracts::get_script_by_contract(
            fnn::ckb::contracts::Contract::SimpleUDT,
            &[0x3bu8; 32],
        );
        let ch =
            self.open_udt_channel(cheater, victim, UDT_FUNDING_AMOUNT, 0, udt_script.clone())?;
        self.start_watchtowers([cheater, victim])?;
        self.drain_external_watchtowers()?;
        let stale_tx = self.runtime.snapshot_commitment_tx(cheater, &ch.channel)?;
        let lock_args = stale_tx
            .output(0)
            .context("UDT stale commitment output 0")?
            .lock()
            .args()
            .raw_data();
        ensure!(
            lock_args.len() >= 36,
            "UDT commitment lock args too short: {}",
            lock_args.len()
        );
        let stale_commit_num = u64::from_be_bytes(lock_args[28..36].try_into().expect("8 bytes"));

        let mut rng = StdRng::seed_from_u64(seed ^ 0x7564_7462_7265_6163);
        let preimage = Hash256::from(rng.random::<[u8; 32]>());
        let pay_amount = 10_000u128;
        let pay_hash: Hash256 = fnn::fiber_types::HashAlgorithm::CkbHash
            .hash(preimage)
            .into();
        let invoice =
            self.add_udt_invoice(victim, pay_amount, preimage, true, udt_script.clone())?;
        let sent_hash = self.pay(
            cheater,
            SendPaymentCommand {
                invoice: Some(invoice),
                ..Default::default()
            },
        )?;
        ensure!(sent_hash == pay_hash);
        self.until("UDT breach setup payment settled", |s| {
            Ok(
                (s.runtime.payment_status(cheater, pay_hash) == Some(PaymentStatus::Success))
                    .then_some(()),
            )
        })?;
        self.wait_udt_channels_drained(&[&ch])?;

        let victim_tower_idx = if self.is_shared_external_watchtower() {
            0
        } else {
            victim
        };
        self.until("UDT victim watchtower recorded revocation", |s| {
            use fnn::watchtower::WatchtowerStore;
            let towers = s
                .runtime
                .watchtowers
                .as_ref()
                .context("watchtower controls missing")?;
            let store = towers[victim_tower_idx].store.borrow();
            let recorded = store.as_ref().is_some_and(|store| {
                store
                    .get_watch_channels_with_nodes()
                    .into_iter()
                    .any(|(_, item)| {
                        item.channel_id == ch.channel
                            && item
                                .revocation_data
                                .as_ref()
                                .is_some_and(|r| r.commitment_number >= stale_commit_num)
                    })
            });
            Ok(recorded.then_some(()))
        })?;
        self.drain_external_watchtowers()?;

        let victim_lock = self
            .runtime
            .channel(victim, &ch.channel)
            .context("UDT victim channel before breach")?
            .get_local_shutdown_script();
        let cheater_lock = self
            .runtime
            .channel(cheater, &ch.channel)
            .context("UDT cheater channel before breach")?
            .get_local_shutdown_script();
        let victim_udt_before = self
            .runtime
            .chain
            .lock_udt_balance(&victim_lock, &udt_script);
        let cheater_udt_before = self
            .runtime
            .chain
            .lock_udt_balance(&cheater_lock, &udt_script);

        let stale_hash = self.runtime.chain.submit_raw_transaction(stale_tx)?;
        self.until("UDT revoked commitment swept by watchtower", |s| {
            s.scan_onchain([victim, cheater])?;
            let settled = s.runtime.chain.commitment_settled(stale_hash);
            let victim_closed = s.runtime.channel(victim, &ch.channel).is_some_and(|st| {
                matches!(
                    st.state,
                    fnn::fiber::ChannelState::Closed(flags)
                        if flags.contains(fnn::fiber_types::CloseFlags::UNCOOPERATIVE_REMOTE)
                            && !flags.contains(fnn::fiber_types::CloseFlags::WAITING_ONCHAIN_SETTLEMENT)
                )
            });
            let cheater_closed = s
                .runtime
                .channel(cheater, &ch.channel)
                .is_some_and(|st| st.is_closed());
            Ok((settled && victim_closed && cheater_closed).then_some(()))
        })?;

        let victim_udt_after = self
            .runtime
            .chain
            .lock_udt_balance(&victim_lock, &udt_script);
        let cheater_udt_after = self
            .runtime
            .chain
            .lock_udt_balance(&cheater_lock, &udt_script);
        let expected_total_udt = ch.before[0] + ch.before[1];
        let victim_delta = victim_udt_after.saturating_sub(victim_udt_before);
        let cheater_delta = if cheater_lock != victim_lock {
            cheater_udt_after.saturating_sub(cheater_udt_before)
        } else {
            0
        };
        if victim_delta != expected_total_udt || cheater_delta != 0 {
            self.coverage
                .record_never_violation("never:balance_conservation_violation");
            anyhow::bail!(
                "UDT revoked-commitment breach sweep mismatch: victim_delta={victim_delta} expected={expected_total_udt} cheater_delta={cheater_delta}"
            );
        }
        for node in [cheater, victim] {
            let store = self.runtime.store(node)?;
            simulation::verify_payment_hash_index(&store).map_err(|err| {
                anyhow::anyhow!("{} UDT breach payment-hash index: {err}", NAMES[node])
            })?;
        }
        self.coverage.hit("udt_revoked_commitment_breach_swept");
        self.runtime.note(format_args!(
            "UDT revoked-commitment breach swept cheater={} victim={} channel={} commit={} udt={victim_delta}",
            NAMES[cheater], NAMES[victim], ch.channel, stale_commit_num
        ));
        Ok(())
    }

    fn udt_coop_shutdown_on(&mut self, ch: &UdtChannel) -> Result<()> {
        let a = ch.sender;
        let b = ch.receiver;
        let channel_id = ch.channel;
        let state_before = self
            .runtime
            .channel(a, &channel_id)
            .context("UDT coop shutdown channel state")?;
        let udt_script = state_before
            .funding_udt_type_script
            .clone()
            .context("UDT coop shutdown udt_type_script")?;
        let expected_a = state_before.to_local_amount;
        let expected_b = state_before.to_remote_amount;
        let lock_a = state_before.get_local_shutdown_script().clone();
        let lock_b = state_before.get_remote_shutdown_script().clone();
        let before_a = self.runtime.chain.lock_udt_balance(&lock_a, &udt_script);
        let before_b = self.runtime.chain.lock_udt_balance(&lock_b, &udt_script);
        let funding = state_before
            .get_funding_transaction_outpoint()
            .context("UDT coop shutdown funding outpoint")?;
        let reply = self.runtime.request(a, |reply| {
            FiberActorCommand::ControlFiberChannel(fnn::fiber::channel::ChannelCommandWithId {
                channel_id,
                command: fnn::fiber::channel::ChannelCommand::Shutdown(
                    fnn::fiber::channel::ShutdownCommand {
                        close_script: None,
                        fee_rate: None,
                        force: false,
                    },
                    reply,
                ),
            })
        })?;
        self.reply("UDT cooperative shutdown request", reply)?;
        let tx_hash = self.until("UDT cooperative shutdown confirmed on both peers", |s| {
            if s.runtime.elapsed().as_millis().is_multiple_of(50) {
                for node in [a, b] {
                    s.runtime.request(node, |reply| {
                        FiberActorCommand::CheckChannelShutdown(channel_id, reply)
                    })?;
                }
            }
            let Some(tx) = s.runtime.chain.confirmed_spend(&funding) else {
                return Ok(None);
            };
            let closed = [a, b].into_iter().all(|node| {
                s.runtime.channel(node, &channel_id).is_some_and(|st| {
                    matches!(
                        st.state,
                        fnn::fiber::ChannelState::Closed(flags)
                            if flags.contains(fnn::fiber_types::CloseFlags::COOPERATIVE)
                    ) && st.shutdown_transaction_hash.clone().map(Hash256::from) == Some(tx)
                })
            });
            Ok(closed.then_some(tx))
        })?;
        let after_a = self.runtime.chain.lock_udt_balance(&lock_a, &udt_script);
        let after_b = self.runtime.chain.lock_udt_balance(&lock_b, &udt_script);
        let delta_a = after_a.saturating_sub(before_a);
        let delta_b = after_b.saturating_sub(before_b);
        if lock_a == lock_b {
            let expected_total = expected_a.saturating_add(expected_b);
            ensure!(
                delta_a == expected_total,
                "UDT cooperative shutdown shared-lock balance mismatch on {}-{}: expected_total={expected_total} actual={delta_a}",
                NAMES[a],
                NAMES[b],
            );
            // Even when both peers share a shutdown lock script, verify the close tx outputs
            // match the exact per-endpoint UDT payout multiset.
            let close_tx = self
                .runtime
                .chain
                .confirmed_transaction(tx_hash)
                .context("UDT coop shutdown confirmed tx missing")?;
            let mut actual_outputs: Vec<u128> = close_tx
                .outputs()
                .into_iter()
                .enumerate()
                .filter_map(|(idx, out)| {
                    (out.type_().to_opt().as_ref() == Some(&udt_script)).then(|| {
                        let data = close_tx
                            .outputs_data()
                            .get(idx)
                            .map(|d| d.raw_data().to_vec())
                            .unwrap_or_default();
                        data.get(..16)
                            .and_then(|s| <[u8; 16]>::try_from(s).ok())
                            .map(u128::from_le_bytes)
                            .unwrap_or(0)
                    })
                })
                .filter(|&amt| amt > 0)
                .collect();
            let mut expected_outputs: Vec<u128> = [expected_a, expected_b]
                .into_iter()
                .filter(|&amt| amt > 0)
                .collect();
            actual_outputs.sort_unstable();
            expected_outputs.sort_unstable();
            ensure!(
                actual_outputs == expected_outputs,
                "UDT cooperative shutdown per-output payout mismatch on {}-{}: expected={expected_outputs:?} actual={actual_outputs:?}",
                NAMES[a],
                NAMES[b],
            );
        } else {
            ensure!(
                delta_a == expected_a && delta_b == expected_b,
                "UDT cooperative shutdown balance mismatch on {}-{}: expected=({expected_a},{expected_b}) actual=({delta_a},{delta_b})",
                NAMES[a],
                NAMES[b],
            );
        }
        self.coverage.hit("udt_coop_shutdown_settled");
        self.runtime.note(format_args!(
            "UDT cooperative shutdown settled {}-{} channel={channel_id} tx={tx_hash}",
            NAMES[a], NAMES[b]
        ));
        Ok(())
    }

    pub(super) fn open_udt_channel(
        &mut self,
        a: usize,
        b: usize,
        amount: u128,
        fee: u128,
        udt_script: Script,
    ) -> Result<UdtChannel> {
        self.until("UDT peers connected", |s| {
            Ok(s.runtime.link(a, b).then_some(()))
        })?;
        let payee = self.runtime.peers[b];
        let reply = self.runtime.request(a, |reply| {
            FiberActorCommand::OpenChannel(
                OpenChannelCommand {
                    pubkey: payee,
                    funding_amount: amount,
                    public: true,
                    one_way: false,
                    shutdown_script: None,
                    funding_udt_type_script: Some(udt_script),
                    commitment_fee_rate: None,
                    commitment_delay_epoch: None,
                    funding_fee_rate: None,
                    tlc_expiry_delta: None,
                    tlc_min_value: None,
                    tlc_fee_proportional_millionths: Some(fee),
                    max_tlc_value_in_flight: None,
                    max_tlc_number_in_flight: None,
                },
                reply,
            )
        })?;
        let temporary = self.reply("open UDT channel", reply)?.channel_id;
        self.until("UDT acceptance request", |s| {
            Ok(s.runtime.nodes.borrow()[b]
                .pending_channels
                .contains(&temporary)
                .then_some(()))
        })?;
        let accept = self.runtime.request(b, |reply| {
            FiberActorCommand::AcceptChannel(
                AcceptChannelCommand {
                    temp_channel_id: temporary,
                    funding_amount: amount,
                    shutdown_script: None,
                    max_tlc_value_in_flight: None,
                    max_tlc_number_in_flight: None,
                    min_tlc_value: None,
                    tlc_fee_proportional_millionths: Some(fee),
                    tlc_expiry_delta: None,
                },
                reply,
            )
        })?;
        let channel = self.reply("accept UDT channel", accept)?.new_channel_id;
        self.wait_online(a, b, &channel)?;
        let st_a = self
            .runtime
            .channel(a, &channel)
            .context("missing UDT opener state")?;
        let st_b = self
            .runtime
            .channel(b, &channel)
            .context("missing UDT acceptor state")?;
        ensure!(
            st_a.funding_udt_type_script.is_some()
                && st_b.funding_udt_type_script.is_some()
                && st_a.get_local_balance() == amount
                && st_b.get_local_balance() == amount,
            "UDT channel {channel} initial balances mismatch"
        );
        self.runtime.note(format_args!(
            "opened UDT V2 channel {}-{} {channel} amount={amount}",
            NAMES[a], NAMES[b]
        ));
        self.runtime.sync_gossip()?;
        Ok(UdtChannel {
            sender: a,
            receiver: b,
            channel,
            before: [st_a.get_local_balance(), st_b.get_local_balance()],
        })
    }

    fn add_udt_invoice(
        &mut self,
        payee: usize,
        amount: u128,
        preimage: Hash256,
        known_preimage: bool,
        udt_script: Script,
    ) -> Result<String> {
        let payment_hash: Hash256 = HashAlgorithm::CkbHash.hash(preimage).into();
        let key = Privkey::from([(payee + 1) as u8; 32]);
        let invoice = InvoiceBuilder::new(Currency::Fibd)
            .amount(Some(amount))
            .payment_hash(payment_hash)
            .udt_type_script(udt_script)
            .payee_pub_key(self.runtime.peers[payee].into())
            .build_with_sign(|msg| SECP256K1.sign_ecdsa_recoverable(msg, &key.0))?;
        let invoice_str = invoice.to_string();
        let mut reply = self.runtime.request(payee, |reply| {
            FiberActorCommand::AddInvoice(invoice, known_preimage.then_some(preimage), reply)
        })?;
        self.until("UDT invoice recorded", |_| {
            receive(&mut reply)?.transpose().map_err(Into::into)
        })?;
        Ok(invoice_str)
    }

    fn wait_udt_route_visible(&mut self, payer: usize, channels: &[&UdtChannel]) -> Result<()> {
        use fnn::fiber::gossip::GossipMessageStore;
        let outpoints: Vec<_> = channels
            .iter()
            .filter_map(|ch| {
                self.runtime
                    .channel(ch.sender, &ch.channel)
                    .and_then(|st| st.get_funding_transaction_outpoint())
            })
            .collect();
        if outpoints.is_empty() {
            return Ok(());
        }
        for _ in 0..8 {
            let store = self.runtime.store(payer)?;
            let all_visible = outpoints.iter().all(|op| {
                store.get_latest_channel_announcement_timestamp(op).is_some()
                    && store.get_latest_channel_update_timestamp(op, true).is_some()
                    && store.get_latest_channel_update_timestamp(op, false).is_some()
            });
            if all_visible {
                return Ok(());
            }
            self.runtime.sync_gossip()?;
        }
        Ok(())
    }

    fn wait_udt_channels_drained(&mut self, channels: &[&UdtChannel]) -> Result<()> {
        let res = self.until("UDT channels drained and online", |s| {
            let drained = channels.iter().all(|ch| {
                s.runtime.link(ch.sender, ch.receiver)
                    && [ch.sender, ch.receiver].into_iter().all(|node| {
                        s.runtime.channel(node, &ch.channel).is_some_and(|st| {
                            st.state == ChannelState::ChannelReady
                                && st.connectivity_state == ChannelConnectivityState::Online
                                && !st.tlc_state.waiting_ack
                                && !st.any_tlc_pending()
                        })
                    })
            });
            Ok(drained.then_some(()))
        });
        res
    }

    fn udt_channel_delta(&self, ch: &UdtChannel, prior_net: i128) -> Result<i128> {
        let st = self
            .runtime
            .channel(ch.sender, &ch.channel)
            .context("missing UDT channel state")?;
        let total_net = ch.before[0] as i128 - st.get_local_balance() as i128;
        Ok(total_net - prior_net)
    }
}
