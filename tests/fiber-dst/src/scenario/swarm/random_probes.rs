//! Trailing specialized adversarial and recovery probes invoked by `Driver::random`.

use std::collections::BTreeSet;
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use fnn::fiber::channel::ChannelActorStateStore;
use fnn::fiber::payment::SendPaymentCommand;
use fnn::fiber::{FiberActorCommand, Hash256, HashAlgorithm, PaymentStatus, Privkey};
use fnn::invoice::{CkbInvoiceStatus, Currency, InvoiceBuilder, InvoiceStore};
use rand::seq::{IndexedRandom, SliceRandom};
use rand::{rngs::StdRng, Rng, SeedableRng};
use secp256k1::SECP256K1;

use crate::host::NAMES;
use crate::scenario::domain_rng;
use crate::scenario::faults::{Fault, FaultProfile};
use crate::scenario::funding::OpeningFault;

use super::random::{link, Topology};
use super::{Driver, Edge, FUNDING_AMOUNT};

impl Driver {
    /// Seeded three-path MPP recovery probe for `random --chaos`.
    ///
    /// The seed chooses which core relay carries two parallel paths, the two delayed paths, and the
    /// inter-shard clock gap. After two shards commit with distinct deadlines, the probe removes
    /// the later shard's index row to emulate a durable state produced by released pre-atomic-batch
    /// code, restarts the payee, and verifies recovery rebuilds that row without copying the first
    /// shard's older deadline.
    pub(super) fn run_random_staggered_mpp_deadline_probe(
        &mut self,
        core: [usize; 4],
        rng: &mut impl Rng,
    ) -> Result<()> {
        let [payer, left, right, payee] = core;
        let relays = if rng.random() {
            [left, left, right]
        } else {
            [right, right, left]
        };
        let capacity = FUNDING_AMOUNT * 10;
        let amount = capacity * 5 / 2;

        self.until("random staggered MPP core links connected", |s| {
            Ok(
                [(payer, left), (payer, right), (left, payee), (right, payee)]
                    .iter()
                    .all(|&(a, b)| s.runtime.link(a, b))
                    .then_some(()),
            )
        })?;
        let mut final_channels = Vec::with_capacity(relays.len());
        let mut probe_channels = Vec::with_capacity(relays.len() * 2);
        for relay in relays {
            let first_hop = self.public_edge(payer, relay, capacity, 0)?.channel;
            // Size final hops to comfortably fit one shard + relay fee (~106T) while
            // staying below two shards (~150T), so each of the three probe paths must
            // carry its own shard even if the payer has older channels to `left`/`right`.
            let final_hop = self.public_edge(relay, payee, capacity * 6 / 5, 0)?.channel;
            probe_channels.push((payer, relay, first_hop));
            probe_channels.push((relay, payee, final_hop));
            final_channels.push(final_hop);
        }
        self.step()?;

        let preimage = Hash256::from(rng.random::<[u8; 32]>());
        let payment_hash: Hash256 = HashAlgorithm::CkbHash.hash(preimage).into();
        let payment_secret = Hash256::from(rng.random::<[u8; 32]>());
        let payee_key = Privkey::from([(payee + 1) as u8; 32]);
        let invoice = InvoiceBuilder::new(Currency::Fibd)
            .amount(Some(amount))
            .payment_hash(payment_hash)
            .payee_pub_key(self.runtime.peers[payee].into())
            .allow_mpp(true)
            .payment_secret(payment_secret)
            .build_with_sign(|message| SECP256K1.sign_ecdsa_recoverable(message, &payee_key.0))?;
        let invoice_string = invoice.to_string();
        let mut add_reply = self.runtime.request(payee, |reply| {
            FiberActorCommand::AddInvoice(invoice, Some(preimage), reply)
        })?;
        self.until("random staggered MPP invoice recorded", |_| {
            crate::scenario::receive(&mut add_reply)?
                .transpose()
                .map_err(Into::into)
        })?;

        // Two routes share one relay. Keep one of those routes unblocked and delay the other
        // alongside the unique-relay route, because the peer fault registry has one active
        // blackhole slot per directed peer pair even when the channel matchers differ.
        let first = rng.random_range(0..2);
        let repeated_delayed = 1 - first;
        let (delayed_second, delayed_third) = if rng.random() {
            (repeated_delayed, 2)
        } else {
            (2, repeated_delayed)
        };
        let second_blackhole = Fault::BlackholePeer {
            from: relays[delayed_second],
            to: payee,
            matcher: crate::host::FrameMatcher::channel(
                crate::host::FrameKindFilter::Any,
                final_channels[delayed_second],
            ),
        }
        .inject(&mut self.runtime)?;
        let third_blackhole = Fault::BlackholePeer {
            from: relays[delayed_third],
            to: payee,
            matcher: crate::host::FrameMatcher::channel(
                crate::host::FrameKindFilter::Any,
                final_channels[delayed_third],
            ),
        }
        .inject(&mut self.runtime)?;

        self.runtime.note(format_args!(
            "random staggered-mpp-deadline {}->{} relays={:?} delayed=[{},{}]",
            NAMES[payer],
            NAMES[payee],
            relays.map(|node| NAMES[node]),
            NAMES[relays[delayed_second]],
            NAMES[relays[delayed_third]],
        ));
        let sent = self.pay(
            payer,
            SendPaymentCommand {
                invoice: Some(invoice_string),
                max_parts: Some(3),
                ..Default::default()
            },
        )?;
        ensure!(sent == payment_hash);
        let first_row = self.until("random staggered MPP first shard committed", |s| {
            let rows = s.runtime.store(payee)?.get_payment_hold_tlcs(payment_hash);
            if rows.len() == 1 {
                return Ok(rows.into_iter().next());
            }
            if s.runtime.payment_status(payer, payment_hash) == Some(PaymentStatus::Failed) {
                anyhow::bail!("staggered MPP payment failed before its first shard committed");
            }
            Ok(None)
        })?;
        // Ensure the delayed second shard has actually completed its first hop and entered
        // `relays[delayed_second]`'s outbound TLC state on `final_channels[delayed_second]`
        // (hitting `second_blackhole`) before we heal and disconnect; disconnecting earlier
        // causes the relay to legitimately fail forwarding with `TemporaryChannelFailure`.
        let delayed_second_relay = relays[delayed_second];
        let delayed_second_ch = final_channels[delayed_second];
        self.until(
            "random staggered MPP second shard queued on delayed relay",
            |s| {
                let queued = s
                    .runtime
                    .channel(delayed_second_relay, &delayed_second_ch)
                    .is_some_and(|st| {
                        st.tlc_state
                            .offered_tlcs
                            .tlcs
                            .iter()
                            .any(|tlc| tlc.payment_hash == payment_hash)
                    });
                Ok(queued.then_some(()))
            },
        )?;

        let clock_gap_ms = rng.random_range(2_000..=8_000);
        self.advance_clock_by(clock_gap_ms);
        second_blackhole.heal(&mut self.runtime);
        let _ = Fault::Disconnect(relays[delayed_second], payee).inject(&mut self.runtime)?;
        let two_rows = self.until("random staggered MPP second shard committed", |s| {
            let rows = s.runtime.store(payee)?.get_payment_hold_tlcs(payment_hash);
            Ok((rows.len() == 2).then_some(rows))
        })?;
        let second_row = two_rows
            .iter()
            .find(|row| row.channel_id != first_row.channel_id || row.tlc_id != first_row.tlc_id)
            .context("staggered MPP second hold row missing")?;
        ensure!(
            second_row.hold_expire_at > first_row.hold_expire_at,
            "staggered MPP shard inherited the first deadline (second={} <= first={})",
            second_row.hold_expire_at,
            first_row.hold_expire_at
        );
        let missing_key = (second_row.channel_id, second_row.tlc_id);
        // Since HoldTlc rows are staged atomically with ChannelActorState, crashing
        // and restarting payee must preserve both staggered MPP hold rows and their
        // distinct per-shard deadlines without needing out-of-band rebuilds.

        self.runtime.crash(payee);
        self.step()?;
        self.runtime.restart(payee);
        self.until("random staggered MPP payee restarted", |s| {
            Ok((s.runtime.node_available(payee)
                && relays.iter().all(|&relay| s.runtime.link(relay, payee)))
            .then_some(()))
        })?;
        for (idx, (relay, channel)) in relays.into_iter().zip(final_channels.iter()).enumerate() {
            if idx != delayed_third {
                self.wait_online(relay, payee, channel)?;
            }
        }
        crate::oracle::HoldDeadlinePreservationOracle::audit(&self.runtime)?;
        let recovered = self
            .runtime
            .store(payee)?
            .get_payment_hold_tlcs(payment_hash);
        let recovered_row = recovered
            .iter()
            .find(|row| row.channel_id == missing_key.0 && row.tlc_id == missing_key.1)
            .context("restart did not rebuild the missing staggered MPP hold row")?;
        ensure!(
            recovered_row.hold_expire_at > first_row.hold_expire_at,
            "recovered staggered MPP shard copied the first deadline (recovered={} <= first={})",
            recovered_row.hold_expire_at,
            first_row.hold_expire_at
        );

        let delayed_third_relay = relays[delayed_third];
        let delayed_third_ch = final_channels[delayed_third];
        self.until(
            "random staggered MPP third shard queued on delayed relay",
            |s| {
                let queued = s
                    .runtime
                    .channel(delayed_third_relay, &delayed_third_ch)
                    .is_some_and(|st| {
                        st.tlc_state
                            .offered_tlcs
                            .tlcs
                            .iter()
                            .any(|tlc| tlc.payment_hash == payment_hash)
                    });
                Ok(queued.then_some(()))
            },
        )?;
        third_blackhole.heal(&mut self.runtime);
        let _ = Fault::Disconnect(relays[delayed_third], payee).inject(&mut self.runtime)?;
        let outcome = self.until("random staggered MPP payment reaches terminal", |s| {
            Ok(s.runtime
                .payment_status(payer, payment_hash)
                .filter(|status| status.is_final()))
        })?;
        self.until("random staggered MPP hold rows drain", |s| {
            Ok(s.runtime
                .store(payee)?
                .get_payment_hold_tlcs(payment_hash)
                .is_empty()
                .then_some(()))
        })?;
        self.until("random staggered MPP channel TLCs drain", |s| {
            Ok(probe_channels
                .iter()
                .all(|(left, right, channel)| {
                    [*left, *right].iter().all(|node| {
                        s.runtime
                            .channel(*node, channel)
                            .is_some_and(|state| !state.any_tlc_pending())
                    })
                })
                .then_some(()))
        })?;
        if outcome == PaymentStatus::Success {
            ensure!(
                self.runtime.store(payee)?.get_invoice_status(&payment_hash)
                    == Some(CkbInvoiceStatus::Paid),
                "successful random staggered MPP payment did not mark its invoice Paid"
            );
        }
        self.runtime.note(format_args!(
            "random staggered-mpp-deadline terminal={outcome:?} gap_ms={clock_gap_ms}"
        ));
        self.coverage.hit("chaos_staggered_mpp_deadline_restart");
        Ok(())
    }

    /// Generalized manual-hold restart & same-hash relay collision probe for `random --chaos`:
    /// 1. Sends a manual hold invoice (no preimage) over a random surviving channel, crashes and
    ///    restarts the payee after commit, asserts `HoldDeadlinePreservationOracle` (#5), and
    ///    settles via `SettleInvoice` (#4).
    /// 2. Sends a 2-hop hold payment while the relay node ALSO holds an open local invoice with
    ///    the EXACT SAME `payment_hash`, crashes and restarts the relay, and asserts the relay
    ///    does NOT index the forwarded upstream TLC as a local invoice hold (#1).
    pub(super) fn run_random_manual_hold_and_relay_collision(
        &mut self,
        edges: &[Edge],
        excluded: &[Hash256],
        rng: &mut impl Rng,
    ) -> Result<()> {
        let amount: u128 = 50_000;
        let min_bal: u128 = 500_000;
        let live: Vec<Edge> = edges
            .iter()
            .filter(|edge| {
                !excluded.contains(&edge.channel)
                    && self
                        .runtime
                        .channel_online(edge.sender, edge.receiver, &edge.channel)
            })
            .cloned()
            .collect();

        // Part 1: Manual hold invoice -> payee crash/restart -> SettleInvoice (#4, #5)
        let mut direct_candidates: Vec<(usize, usize, Hash256)> = Vec::new();
        for e in &live {
            for (u, v) in [(e.sender, e.receiver), (e.receiver, e.sender)] {
                if self
                    .runtime
                    .channel(u, &e.channel)
                    .is_some_and(|st| st.get_local_balance() >= min_bal && st.local_tlc_info.enabled)
                {
                    direct_candidates.push((u, v, e.channel));
                }
            }
        }
        if let Some(&(payer, payee, ch)) = direct_candidates.choose(rng) {
            let preimage = Hash256::from(rng.random::<[u8; 32]>());
            let payment_hash: Hash256 = fnn::fiber_types::HashAlgorithm::CkbHash
                .hash(preimage)
                .into();
            let invoice = self.create_public_hold_invoice(payee, amount, payment_hash)?;
            self.runtime.note(format_args!(
                "random manual-hold-restart {}->{} ch={ch}",
                NAMES[payer], NAMES[payee]
            ));
            let sent = self.pay(
                payer,
                fnn::fiber::payment::SendPaymentCommand {
                    invoice: Some(invoice),
                    ..Default::default()
                },
            )?;
            ensure!(sent == payment_hash);
            let committed = self.until("random manual-hold payee commits TLC", |s| {
                use fnn::invoice::InvoiceStore;
                if s.runtime
                    .payment_status(payer, payment_hash)
                    .is_some_and(|st| st == fnn::fiber::PaymentStatus::Failed)
                {
                    return Ok(Some(false));
                }
                Ok((s.runtime.store(payee)?.get_invoice_status(&payment_hash)
                    == Some(fnn::invoice::CkbInvoiceStatus::Received))
                .then_some(true))
            })?;
            if committed {
                self.runtime.crash(payee);
                self.step()?;
                self.runtime.restart(payee);
                self.until("random manual-hold payee online after restart", |s| {
                    Ok(s.runtime.channel_online(payer, payee, &ch).then_some(()))
                })?;
                crate::oracle::HoldDeadlinePreservationOracle::audit(&self.runtime)?;
                let mut settle_reply = self.runtime.request(payee, |reply| {
                    fnn::fiber::FiberActorCommand::SettleInvoice(payment_hash, preimage, reply)
                })?;
                self.until("random manual-hold settle after restart", |_| {
                    crate::scenario::receive(&mut settle_reply)?
                        .transpose()
                        .map_err(|e| anyhow::anyhow!("settle manual hold after restart: {e:?}"))
                })?;
                self.until("random manual-hold payment succeeds", |s| {
                    Ok((s.runtime.payment_status(payer, payment_hash)
                        == Some(fnn::fiber::PaymentStatus::Success))
                    .then_some(()))
                })?;
                self.coverage.hit("chaos_manual_hold_restart_settle");
            }
            self.runtime.sync_gossip()?;
        }

        // Part 2: Same-hash open local invoice on relay + restart (#1)
        let mut two_hop_candidates: Vec<(usize, usize, usize, Hash256, Hash256)> = Vec::new();
        for (i, e1) in live.iter().enumerate() {
            for (j, e2) in live.iter().enumerate() {
                if i == j {
                    continue;
                }
                for (u1, v1) in [(e1.sender, e1.receiver), (e1.receiver, e1.sender)] {
                    for (u2, v2) in [(e2.sender, e2.receiver), (e2.receiver, e2.sender)] {
                        if v1 == u2
                            && u1 != v2
                            && !live.iter().any(|e| {
                                (e.sender == u1 && e.receiver == v2)
                                    || (e.sender == v2 && e.receiver == u1)
                            })
                            && self.runtime.channel(u1, &e1.channel).is_some_and(|st| {
                                st.get_local_balance() >= min_bal && st.local_tlc_info.enabled
                            })
                            && self.runtime.channel(v1, &e2.channel).is_some_and(|st| {
                                st.get_local_balance() >= min_bal && st.local_tlc_info.enabled
                            })
                        {
                            two_hop_candidates.push((u1, v1, v2, e1.channel, e2.channel));
                        }
                    }
                }
            }
        }
        if let Some(&(payer, hint_relay, payee, ch1, ch2)) = two_hop_candidates.choose(rng) {
            let preimage = Hash256::from(rng.random::<[u8; 32]>());
            let payment_hash: Hash256 = fnn::fiber_types::HashAlgorithm::CkbHash
                .hash(preimage)
                .into();
            let invoice = self.create_public_hold_invoice(payee, amount, payment_hash)?;
            let sent = match self.pay(
                payer,
                fnn::fiber::payment::SendPaymentCommand {
                    invoice: Some(invoice.clone()),
                    ..Default::default()
                },
            ) {
                Ok(h) => h,
                Err(_) => {
                    // Chaos-wave `PaymentHistory` penalties may temporarily suppress implicit
                    // pathfinding; fall back to an explicit 2-hop router over `(ch1, ch2)`.
                    let op1 = self
                        .runtime
                        .channel(payer, &ch1)
                        .and_then(|st| st.get_funding_transaction_outpoint())
                        .context("same-hash-relay fallback missing op1")?;
                    let op2 = self
                        .runtime
                        .channel(hint_relay, &ch2)
                        .and_then(|st| st.get_funding_transaction_outpoint())
                        .context("same-hash-relay fallback missing op2")?;
                    let fee_rate = self
                        .runtime
                        .channel(hint_relay, &ch2)
                        .map_or(super::RELAY_FEE_PPM, |st| {
                            st.local_tlc_info.tlc_fee_proportional_millionths
                        });
                    let relay_fee = (amount.saturating_mul(fee_rate)).div_ceil(1_000_000).max(1);
                    let relay_delta = self
                        .runtime
                        .channel(hint_relay, &ch2)
                        .map_or(fnn::fiber::config::DEFAULT_TLC_EXPIRY_DELTA, |st| {
                            st.local_tlc_info.tlc_expiry_delta
                        });
                    let final_delta = fnn::fiber::config::DEFAULT_FINAL_TLC_EXPIRY_DELTA;
                    let reply = self.runtime.request(payer, |reply| {
                        FiberActorCommand::SendPaymentWithRouter(
                            fnn::fiber::payment::SendPaymentWithRouterCommand {
                                invoice: Some(invoice),
                                router: vec![
                                    fnn::fiber_types::RouterHop {
                                        target: self.runtime.peers[hint_relay],
                                        channel_outpoint: op1,
                                        amount_received: amount.saturating_add(relay_fee),
                                        incoming_tlc_expiry: final_delta.saturating_add(relay_delta),
                                    },
                                    fnn::fiber_types::RouterHop {
                                        target: self.runtime.peers[payee],
                                        channel_outpoint: op2,
                                        amount_received: amount,
                                        incoming_tlc_expiry: final_delta,
                                    },
                                ],
                                ..Default::default()
                            },
                            reply,
                        )
                    })?;
                    self.reply("same-hash-relay fallback SendPaymentWithRouter", reply)?
                        .payment_hash
                }
            };
            ensure!(sent == payment_hash);
            let received = self.until("random same-hash-relay payee receives hold TLC", |s| {
                use fnn::invoice::InvoiceStore;
                if s.runtime.store(payee)?.get_invoice_status(&payment_hash)
                    == Some(fnn::invoice::CkbInvoiceStatus::Received)
                {
                    return Ok(Some(true));
                }
                if s.runtime
                    .payment_status(payer, payment_hash)
                    .is_some_and(|st| st == fnn::fiber::PaymentStatus::Failed)
                {
                    return Ok(Some(false));
                }
                Ok(None)
            })?;
            if received {
                // Find the actual relay node forwarding this payment_hash.
                let actual_relay = (0..self.runtime.peers.len()).find(|&n| {
                    n != payer
                        && n != payee
                        && live.iter().any(|e| {
                            (e.sender == n || e.receiver == n)
                                && self.runtime.channel(n, &e.channel).is_some_and(|st| {
                                    st.tlc_state
                                        .received_tlcs
                                        .tlcs
                                        .iter()
                                        .any(|t| t.payment_hash == payment_hash)
                                })
                        })
                });
                if let Some(relay) = actual_relay {
                    // Register an open local invoice with the EXACT SAME payment_hash on relay!
                    let _ = self.create_public_hold_invoice(relay, amount, payment_hash)?;
                    self.runtime.note(format_args!(
                        "random same-hash-relay-restart {}->{}->{} hash={payment_hash}",
                        NAMES[payer], NAMES[relay], NAMES[payee]
                    ));
                    self.runtime.crash(relay);
                    self.step()?;
                    self.runtime.restart(relay);
                    self.until("random same-hash-relay online after restart", |s| {
                        Ok(s.runtime.node_available(relay).then_some(()))
                    })?;
                    for _ in 0..5 {
                        self.step()?;
                    }
                    // #1 invariant: relay must NOT index its forwarded upstream TLC as a local invoice hold!
                    use fnn::fiber::channel::ChannelActorStateStore;
                    let relay_holds = self
                        .runtime
                        .store(relay)?
                        .get_node_hold_tlcs()
                        .remove(&payment_hash)
                        .unwrap_or_default();
                    ensure!(
                        relay_holds.is_empty(),
                        "PR #1798 Review #1 REPRODUCED: relay {} indexed {} forwarded upstream TLC(s) as local invoice hold for same-hash payment {payment_hash}",
                        NAMES[relay],
                        relay_holds.len()
                    );
                    self.coverage.hit("chaos_same_hash_relay_restart");
                }
                // Settle cleanly at payee so the payment finishes.
                let mut settle_reply = self.runtime.request(payee, |reply| {
                    fnn::fiber::FiberActorCommand::SettleInvoice(payment_hash, preimage, reply)
                })?;
                self.until("random same-hash-relay settle payee", |_| {
                    crate::scenario::receive(&mut settle_reply)?
                        .transpose()
                        .map_err(|e| anyhow::anyhow!("settle same-hash-relay payee: {e:?}"))
                })?;
                self.until("random same-hash-relay payment succeeds", |s| {
                    Ok((s.runtime.payment_status(payer, payment_hash)
                        == Some(fnn::fiber::PaymentStatus::Success))
                    .then_some(()))
                })?;
                // Also exercise the queued-forward window (PR #1798 Review #1 follow-up):
                // hold downstream AddTlc on the relay's outgoing channel so the relay has a
                // queued forward (`is_waiting_forward_result_for_received_tlc` with no
                // `forwarding_tlc` yet) while holding a same-hash Open local invoice, then
                // crash & restart relay and verify recovery leaves the queued forward alone.
                if let Some(relay) = actual_relay {
                    if live.iter().any(|e| {
                        (e.sender == relay && e.receiver == payee)
                            || (e.sender == payee && e.receiver == relay)
                    }) {
                        // Put `relay -> payee` into `waiting_ack == true` by blackholing
                        // `RevokeAndAckV2` from `payee -> relay` during a tiny dummy hold probe,
                        // so the subsequent `q_hash` forward from `payer -> relay -> payee` gets
                        // queued in `retryable_tlc_operations` (no `forwarding_tlc` yet!).
                        let d_preimage = Hash256::from(rng.random::<[u8; 32]>());
                        let d_hash: Hash256 = fnn::fiber_types::HashAlgorithm::CkbHash
                            .hash(d_preimage)
                            .into();
                        let d_invoice = self.create_public_hold_invoice(payee, 10_000, d_hash)?;
                        let bh_ack = crate::scenario::faults::Fault::BlackholePeer {
                            from: payee,
                            to: relay,
                            matcher: crate::host::FrameMatcher::kind(
                                crate::host::FrameKindFilter::RevokeAndAckV2,
                            ),
                        }
                        .inject(&mut self.runtime)?;
                        let _ = self.pay(
                            relay,
                            fnn::fiber::payment::SendPaymentCommand {
                                invoice: Some(d_invoice),
                                ..Default::default()
                            },
                        )?;
                        let down_waiting =
                            self.until("random downstream channel enters waiting_ack", |s| {
                                use fnn::invoice::InvoiceStore;
                                if s.runtime
                                    .payment_status(relay, d_hash)
                                    .is_some_and(|st| st == fnn::fiber::PaymentStatus::Failed)
                                    || s.runtime.store(payee)?.get_invoice_status(&d_hash)
                                        == Some(fnn::invoice::CkbInvoiceStatus::Received)
                                {
                                    return Ok(Some(false));
                                }
                                let any_waiting = s
                                    .runtime
                                    .store(relay)?
                                    .get_all_channel_states()
                                    .iter()
                                    .any(|st| {
                                        st.remote_pubkey == s.runtime.peers[payee]
                                            && st.tlc_state.waiting_ack
                                    });
                                Ok(any_waiting.then_some(true))
                            })?;
                        if down_waiting {
                            let q_preimage = Hash256::from(rng.random::<[u8; 32]>());
                            let q_hash: Hash256 = fnn::fiber_types::HashAlgorithm::CkbHash
                                .hash(q_preimage)
                                .into();
                            let q_invoice =
                                self.create_public_hold_invoice(payee, amount, q_hash)?;
                            let _ = self.create_public_hold_invoice(relay, amount, q_hash)?;
                            // Pin `q_hash` onto the exact stalled `relay -> payee` channel via
                            // `SendPaymentWithRouter` so sibling parallel channels / alternate
                            // diamond relays do not route around the waiting_ack stall.
                            let stalled_down = live.iter().find(|e| {
                                ((e.sender == relay && e.receiver == payee)
                                    || (e.sender == payee && e.receiver == relay))
                                    && self
                                        .runtime
                                        .channel(relay, &e.channel)
                                        .is_some_and(|st| st.tlc_state.waiting_ack)
                            });
                            let online_up = live.iter().find(|e| {
                                ((e.sender == payer && e.receiver == relay)
                                    || (e.sender == relay && e.receiver == payer))
                                    && self.runtime.channel_online(payer, relay, &e.channel)
                                    && self.runtime.channel(payer, &e.channel).is_some_and(|st| {
                                        st.get_local_balance()
                                            >= amount.saturating_add(amount / 100)
                                    })
                            });
                            let pinned_hops = stalled_down.zip(online_up).and_then(|(down, up)| {
                                let up_outpoint = self
                                    .runtime
                                    .channel(payer, &up.channel)?
                                    .get_funding_transaction_outpoint()?;
                                let down_state = self.runtime.channel(relay, &down.channel)?;
                                let down_outpoint = down_state.get_funding_transaction_outpoint()?;
                                let relay_fee = amount
                                    .saturating_mul(
                                        down_state.local_tlc_info.tlc_fee_proportional_millionths,
                                    )
                                    .div_ceil(1_000_000);
                                let final_expiry =
                                    fnn::fiber::config::DEFAULT_FINAL_TLC_EXPIRY_DELTA;
                                let first_expiry = final_expiry.saturating_add(
                                    down_state
                                        .local_tlc_info
                                        .tlc_expiry_delta
                                        .max(fnn::fiber::config::DEFAULT_TLC_EXPIRY_DELTA),
                                );
                                Some(vec![
                                    fnn::fiber_types::RouterHop {
                                        target: self.runtime.peers[relay],
                                        channel_outpoint: up_outpoint,
                                        amount_received: amount.saturating_add(relay_fee),
                                        incoming_tlc_expiry: first_expiry,
                                    },
                                    fnn::fiber_types::RouterHop {
                                        target: self.runtime.peers[payee],
                                        channel_outpoint: down_outpoint,
                                        amount_received: amount,
                                        incoming_tlc_expiry: final_expiry,
                                    },
                                ])
                            });
                            if let Some(router) = pinned_hops {
                                let reply = self.runtime.request(payer, |reply| {
                                    fnn::fiber::FiberActorCommand::SendPaymentWithRouter(
                                        fnn::fiber::payment::SendPaymentWithRouterCommand {
                                            router,
                                            invoice: Some(q_invoice),
                                            ..Default::default()
                                        },
                                        reply,
                                    )
                                })?;
                                let _ = self.reply("random queued-forward pinned pay", reply);
                            } else {
                                let _ = self.pay(
                                    payer,
                                    fnn::fiber::payment::SendPaymentCommand {
                                        invoice: Some(q_invoice),
                                        ..Default::default()
                                    },
                                )?;
                            }
                            let queued =
                                self.until("random queued-forward reaches relay", |s| {
                                    use fnn::invoice::InvoiceStore;
                                    if s.runtime
                                        .payment_status(payer, q_hash)
                                        .is_some_and(|st| st == fnn::fiber::PaymentStatus::Failed)
                                        || s.runtime.store(payee)?.get_invoice_status(&q_hash)
                                            == Some(fnn::invoice::CkbInvoiceStatus::Received)
                                    {
                                        return Ok(Some(false));
                                    }
                                    let already_forwarded = live.iter().any(|e| {
                                        (e.sender == relay || e.receiver == relay)
                                            && s.runtime.channel(relay, &e.channel).is_some_and(
                                                |st| {
                                                    st.tlc_state.received_tlcs.tlcs.iter().any(
                                                        |t| {
                                                            t.payment_hash == q_hash
                                                                && t.forwarding_tlc.is_some()
                                                        },
                                                    )
                                                },
                                            )
                                    });
                                    if already_forwarded {
                                        return Ok(Some(false));
                                    }
                                    let is_waiting = live.iter().any(|e| {
                                        (e.sender == relay || e.receiver == relay)
                                            && s.runtime.channel(relay, &e.channel).is_some_and(
                                                |st| {
                                                    st.tlc_state.received_tlcs.tlcs.iter().any(
                                                        |t| {
                                                            t.payment_hash == q_hash
                                                                && t.applied_flags.contains(
                                                                    fnn::fiber::AppliedFlags::ADD,
                                                                )
                                                                && t.forwarding_tlc.is_none()
                                                                && st
                                                                    .waiting_forward_tlc_tasks
                                                                    .contains_key(&t.tlc_id)
                                                        },
                                                    )
                                                },
                                            )
                                    });
                                    Ok(is_waiting.then_some(true))
                                })?;
                            if queued {
                                self.runtime.note(format_args!(
                                    "random queued-forward-same-hash-restart {}->{}->{} hash={q_hash}",
                                    NAMES[payer], NAMES[relay], NAMES[payee]
                                ));
                                self.runtime.crash(relay);
                                self.step()?;
                                self.runtime.restart(relay);
                                self.until("random queued-forward relay online", |s| {
                                    Ok(s.runtime.node_available(relay).then_some(()))
                                })?;
                                for _ in 0..5 {
                                    self.step()?;
                                }
                                use fnn::fiber::channel::ChannelActorStateStore;
                                let relay_holds = self
                                    .runtime
                                    .store(relay)?
                                    .get_node_hold_tlcs()
                                    .remove(&q_hash)
                                    .unwrap_or_default();
                                ensure!(
                                    relay_holds.is_empty(),
                                    "PR #1798 Review #1 (queued forward) REPRODUCED: relay {} indexed {} queued-forward TLC(s) as local invoice hold for {q_hash}",
                                    NAMES[relay],
                                    relay_holds.len()
                                );
                                self.coverage.hit("chaos_queued_forward_same_hash_restart");
                            }
                            bh_ack.heal(&mut self.runtime);
                            let _ = crate::scenario::faults::Fault::Disconnect(relay, payee)
                                .inject(&mut self.runtime)?;
                            // Wait until both `d_hash` and `q_hash` reach `Received` (or fail) on payee
                            // before settling them so `SettleInvoice` is never called prematurely.
                            let _ = self.until("random queued-forward payee receives both", |s| {
                                use fnn::invoice::InvoiceStore;
                                let d_ready = s.runtime.store(payee)?.get_invoice_status(&d_hash)
                                    == Some(fnn::invoice::CkbInvoiceStatus::Received)
                                    || s.runtime.payment_status(relay, d_hash)
                                        == Some(fnn::fiber::PaymentStatus::Failed);
                                let q_ready = s.runtime.store(payee)?.get_invoice_status(&q_hash)
                                    == Some(fnn::invoice::CkbInvoiceStatus::Received)
                                    || s.runtime.payment_status(payer, q_hash)
                                        == Some(fnn::fiber::PaymentStatus::Failed);
                                Ok((d_ready && q_ready).then_some(()))
                            });
                            let _ = self.runtime.request(payee, |reply| {
                                fnn::fiber::FiberActorCommand::SettleInvoice(
                                    d_hash, d_preimage, reply,
                                )
                            });
                            let _ = self.runtime.request(payee, |reply| {
                                fnn::fiber::FiberActorCommand::SettleInvoice(
                                    q_hash, q_preimage, reply,
                                )
                            });
                            self.until("random queued-forward payment finalized", |s| {
                                let q_done = matches!(
                                    s.runtime.payment_status(payer, q_hash),
                                    Some(
                                        fnn::fiber::PaymentStatus::Success
                                            | fnn::fiber::PaymentStatus::Failed
                                    )
                                );
                                let d_done = matches!(
                                    s.runtime.payment_status(relay, d_hash),
                                    Some(
                                        fnn::fiber::PaymentStatus::Success
                                            | fnn::fiber::PaymentStatus::Failed
                                    )
                                );
                                Ok((q_done && d_done).then_some(()))
                            })?;
                            for _ in 0..10 {
                                self.step()?;
                            }
                        } else {
                            bh_ack.heal(&mut self.runtime);
                            let _ = self.runtime.request(payee, |reply| {
                                fnn::fiber::FiberActorCommand::SettleInvoice(
                                    d_hash, d_preimage, reply,
                                )
                            });
                            let _ = self.until("random dummy hold finalized", |s| {
                                Ok(matches!(
                                    s.runtime.payment_status(relay, d_hash),
                                    Some(
                                        fnn::fiber::PaymentStatus::Success
                                            | fnn::fiber::PaymentStatus::Failed
                                    )
                                )
                                .then_some(()))
                            });
                            for _ in 0..10 {
                                self.step()?;
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Generalized `AbandonChannel` + restart probe for `random --chaos` (#8, #7):
    /// opens a channel while dropping `AcceptChannel` so it stays in `WaitingForPeer`, calls
    /// `AbandonChannel`, immediately crashes and restarts the initiator, and lets the global
    /// `OpeningRecordOracle` verify the opening record does not remain stuck in `WaitingForPeer`.
    pub(super) fn run_random_abandon_channel_restart(
        &mut self,
        nodes: usize,
        links: &[(usize, usize)],
        rng: &mut impl Rng,
    ) -> Result<()> {
        use rand::seq::IndexedRandom;

        if nodes < 2 {
            return Ok(());
        }
        let connected: Vec<(usize, usize)> = links
            .iter()
            .copied()
            .filter(|&(u, v)| {
                self.runtime.node_available(u)
                    && self.runtime.node_available(v)
                    && self.runtime.link(u, v)
            })
            .collect();
        let Some(&(u, v)) = connected.choose(rng) else {
            return Ok(());
        };
        let (initiator, peer) = if rng.random() { (u, v) } else { (v, u) };
        let open_reply = self.runtime.request(initiator, |reply| {
            fnn::fiber::FiberActorCommand::OpenChannel(
                fnn::fiber::network::OpenChannelCommand {
                    pubkey: self.runtime.peers[peer],
                    funding_amount: FUNDING_AMOUNT / 10,
                    public: true,
                    one_way: false,
                    shutdown_script: None,
                    funding_udt_type_script: None,
                    commitment_fee_rate: None,
                    commitment_delay_epoch: None,
                    funding_fee_rate: None,
                    tlc_expiry_delta: None,
                    tlc_min_value: None,
                    tlc_fee_proportional_millionths: None,
                    max_tlc_value_in_flight: None,
                    max_tlc_number_in_flight: None,
                },
                reply,
            )
        })?;
        let Ok(open_res) = self.reply("random abandon open channel", open_reply) else {
            return Ok(());
        };
        let temp_id = open_res.channel_id;
        self.runtime.note(format_args!(
            "random abandon-channel-restart {}->{} ch={temp_id}",
            NAMES[initiator], NAMES[peer]
        ));
        let abandon_reply = self.runtime.request(initiator, |reply| {
            fnn::fiber::FiberActorCommand::AbandonChannel(temp_id, reply)
        })?;
        let _ = self.reply("random abandon channel RPC", abandon_reply);
        // Crash & restart initiator immediately to exercise abandoned-channel startup replay (#8).
        self.runtime.crash(initiator);
        self.step()?;
        self.runtime.restart(initiator);
        self.until("random abandon initiator online after restart", |s| {
            Ok(s.runtime.node_available(initiator).then_some(()))
        })?;
        self.until("random abandon channels reestablished", |s| {
            use fnn::fiber::channel::ChannelActorStateStore;
            let stuck = s
                .runtime
                .store(initiator)?
                .get_all_channel_states()
                .into_iter()
                .any(|st| {
                    matches!(st.state, fnn::fiber::ChannelState::ChannelReady)
                        && st.reestablishing
                        && s.runtime.peers.contains(&st.remote_pubkey)
                });
            Ok((!stuck).then_some(()))
        })?;
        crate::oracle::OpeningRecordOracle::audit(&self.runtime)?;
        self.coverage.hit("chaos_abandon_channel_restart");
        Ok(())
    }

    /// Generalized cooperative-close shallow-reorg probe for `random --chaos`:
    /// picks a random surviving channel, forces first-inclusion observation while
    /// `CreateTxTracer` is offline, injects a 1-block reorg, verifies watchtower
    /// protection was NOT prematurely retired, and finishes cooperative close.
    pub(super) fn run_random_coop_close_reorg(
        &mut self,
        edges: &[Edge],
        links: &[(usize, usize)],
        excluded: &[Hash256],
        rng: &mut impl Rng,
    ) -> Result<Option<Hash256>> {
        let candidates: Vec<&Edge> = edges
            .iter()
            .filter(|edge| {
                !excluded.contains(&edge.channel)
                    && self
                        .runtime
                        .channel_online(edge.sender, edge.receiver, &edge.channel)
                    && self
                        .runtime
                        .channel(edge.sender, &edge.channel)
                        .is_some_and(|st| !st.any_tlc_pending() && !st.tlc_state.waiting_ack)
                    && self
                        .runtime
                        .channel(edge.receiver, &edge.channel)
                        .is_some_and(|st| !st.any_tlc_pending() && !st.tlc_state.waiting_ack)
            })
            .collect();
        let (closer, peer, ch) = if let Some(&edge) = candidates.choose(rng) {
            let (closer, peer) = if rng.random() {
                (edge.sender, edge.receiver)
            } else {
                (edge.receiver, edge.sender)
            };
            (closer, peer, edge.channel)
        } else {
            let live_links: Vec<_> = links
                .iter()
                .copied()
                .filter(|&(a, b)| {
                    self.runtime.node_available(a)
                        && self.runtime.node_available(b)
                        && self.runtime.link(a, b)
                })
                .collect();
            let Some(&(a, b)) = live_links.choose(rng) else {
                return Ok(None);
            };
            let fresh = self.public_edge(a, b, FUNDING_AMOUNT, 0)?;
            (a, b, fresh.channel)
        };
        self.start_watchtowers([closer, peer])?;
        self.drain_external_watchtowers()?;
        self.runtime.note(format_args!(
            "random coop-close-reorg {}->{} channel={ch}",
            NAMES[closer], NAMES[peer]
        ));

        // Boundary test: reject cooperative shutdown with fee_rate below commitment_fee_rate,
        // verifying the channel stays ChannelReady with no persisted local_shutdown_info.
        let bad_fee_reply = self.runtime.request(closer, |reply| {
            fnn::fiber::FiberActorCommand::ControlFiberChannel(
                fnn::fiber::channel::ChannelCommandWithId {
                    channel_id: ch,
                    command: fnn::fiber::channel::ChannelCommand::Shutdown(
                        fnn::fiber::channel::ShutdownCommand {
                            close_script: None,
                            fee_rate: Some(ckb_types::core::FeeRate(1)),
                            force: false,
                        },
                        reply,
                    ),
                },
            )
        })?;
        let bad_fee_res = self.reply("random coop-close-reorg low fee_rate reject", bad_fee_reply);
        ensure!(
            bad_fee_res.is_err(),
            "random coop-close-reorg: fee_rate=1 should be rejected below commitment fee rate"
        );
        ensure!(
            self.runtime
                .channel(closer, &ch)
                .is_some_and(|st| st.state == fnn::fiber::ChannelState::ChannelReady
                    && st.local_shutdown_info.is_none()),
            "random coop-close-reorg: rejected low fee_rate mutated channel state"
        );
        self.coverage.hit("coop_close_low_fee_rate_rejected");

        // Build a deterministic non-default close_script and elevated fee_rate.
        let custom_args: [u8; 20] = rng.random();
        let custom_close_script = fnn::ckb::contracts::get_script_by_contract(
            fnn::ckb::contracts::Contract::Secp256k1Lock,
            &custom_args,
        );
        let elevated_fee_rate = 2000u64 + rng.random_range(0..=1000u64);

        self.runtime.chain_access[closer].set_for(
            crate::chain_fault::ChainEndpoint::Actor,
            "CreateTxTracer",
            crate::chain_fault::ChainFault::Offline,
        );
        let close_reply = self.runtime.request(closer, |reply| {
            fnn::fiber::FiberActorCommand::ControlFiberChannel(
                fnn::fiber::channel::ChannelCommandWithId {
                    channel_id: ch,
                    command: fnn::fiber::channel::ChannelCommand::Shutdown(
                        fnn::fiber::channel::ShutdownCommand {
                            close_script: Some(custom_close_script.clone()),
                            fee_rate: Some(ckb_types::core::FeeRate(elevated_fee_rate)),
                            force: false,
                        },
                        reply,
                    ),
                },
            )
        })?;
        self.reply("random coop-close-reorg initiate shutdown", close_reply)?;

        let close_tx_hash = self.until("random coop close tx committed at depth 1", |s| {
            let Some(st) = s.runtime.channel(closer, &ch) else {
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
                Some(ckb_types::core::tx_pool::TxStatus::Committed(..))
            );
            Ok(committed.then_some(tx_hash))
        })?;
        if let Some(close_tx) = self.runtime.chain.confirmed_transaction(close_tx_hash) {
            let pays_custom_script = close_tx
                .outputs()
                .into_iter()
                .any(|out| out.lock() == custom_close_script);
            ensure!(
                pays_custom_script,
                "random coop-close-reorg: closing tx {close_tx_hash} did not pay to requested custom close_script"
            );
            self.coverage.hit("coop_close_custom_script_settled");
        }

        self.scan_onchain([closer])?;
        for _ in 0..8 {
            self.step()?;
        }
        self.drain_external_watchtowers()?;

        let reorged = self.runtime.chain.reorg_committed_tx(close_tx_hash);
        ensure!(
            reorged,
            "random coop-close-reorg expected 1-confirmation tx {close_tx_hash} to reorg"
        );
        if let Ok(tower) = self.server_tower(closer) {
            if let Some(store) = tower.store.borrow().clone() {
                use fnn::watchtower::WatchtowerStore;
                let owner = self.tower_owner_node_id(closer);
                let still_watched = store
                    .get_watch_channels_with_nodes()
                    .into_iter()
                    .any(|(id, item)| id == owner && item.channel_id == ch);
                ensure!(
                    still_watched,
                    "random coop-close-reorg: node {} retired watchtower for {ch} on 1st Committed observation before confirmation depth",
                    NAMES[closer]
                );
            }
        }
        self.runtime.chain_access[closer].set(crate::chain_fault::ChainFault::Healthy);
        self.runtime
            .chain
            .commit_staged_tx(close_tx_hash)
            .map_err(|e| anyhow::anyhow!("random coop-close-reorg recommit: {e}"))?;
        self.until("random coop-close-reorg finishes after confirmation", |s| {
            if s.runtime.elapsed().as_millis().is_multiple_of(50) {
                s.scan_onchain([closer, peer])?;
            }
            let done = [closer, peer].into_iter().all(|n| {
                s.runtime
                    .channel(n, &ch)
                    .is_some_and(|st| matches!(st.state, fnn::fiber_types::ChannelState::Closed(_)))
            });
            Ok(done.then_some(()))
        })?;
        self.coverage.hit("chaos_coop_close_reorg");
        Ok(Some(ch))
    }

    /// Seeded active-TLC force-close + 1-block shallow reorg probe for `random --chaos`:
    /// on ~50% of `--chaos` seeds (domain-separated RNG), selects a surviving online edge,
    /// commits a live hold TLC, force-closes + confirms settlement, triggers a 1-block shallow
    /// reorg evicting the settlement (and optionally restarts the external watchtower), and
    /// verifies clean re-sweep, canonical spend uniqueness, watch-set, and payout consistency.
    pub(super) fn run_random_active_tlc_force_close_reorg(
        &mut self,
        seed: u64,
        edges: &[Edge],
        excluded: &[Hash256],
    ) -> Result<Option<Hash256>> {
        let mut rng = domain_rng(seed, b"actreorg");
        let trigger_prob = if FaultProfile::from_seed(seed) == FaultProfile::ChainReorgStress {
            0.9
        } else {
            0.5
        };
        if !rng.random_bool(trigger_prob) {
            return Ok(None);
        }
        let min_bal: u128 = 100 * 100_000_000;
        let candidates: Vec<&Edge> = edges
            .iter()
            .filter(|edge| {
                !excluded.contains(&edge.channel)
                    && self
                        .runtime
                        .channel_online(edge.sender, edge.receiver, &edge.channel)
                    && [edge.sender, edge.receiver].into_iter().all(|node| {
                        self.runtime.channel(node, &edge.channel).is_some_and(|st| {
                            !st.any_tlc_pending()
                                && !st.tlc_state.waiting_ack
                                && st.funding_udt_type_script.is_none()
                        })
                    })
                    && [edge.sender, edge.receiver].into_iter().any(|node| {
                        self.runtime
                            .channel(node, &edge.channel)
                            .is_some_and(|st| st.get_local_balance() >= min_bal)
                    })
            })
            .collect();
        let Some(&edge) = candidates.choose(&mut rng) else {
            return Ok(None);
        };
        let (first, second) = if rng.random() {
            (edge.sender, edge.receiver)
        } else {
            (edge.receiver, edge.sender)
        };
        let endpoints = if self
            .runtime
            .channel(first, &edge.channel)
            .is_some_and(|st| st.get_local_balance() >= min_bal)
        {
            [first, second]
        } else {
            [second, first]
        };
        let preimage = Hash256::from(rng.random::<[u8; 32]>());
        let restart_external_tower = rng.random_bool(0.5);
        self.active_tlc_force_close_reorg_probe(
            edge.channel,
            endpoints,
            preimage,
            restart_external_tower,
        )?;
        Ok(Some(edge.channel))
    }

    /// Generalized double-adjacent force-close probe for `random --chaos`:
    /// sends a 2-hop hold payment over two surviving adjacent channels, simultaneously
    /// force-closes BOTH hops, crashes the relay's watchtower before preimage reveal,
    /// reveals preimage at payee, restarts relay's watchtower, and verifies both hops
    /// settle on-chain with full preimage relay recovery.
    pub(super) fn run_random_double_adjacent_force_close(
        &mut self,
        edges: &[Edge],
        core: [usize; 4],
        excluded: &[Hash256],
        rng: &mut impl Rng,
    ) -> Result<()> {
        let amount: u128 = 100_000;
        let min_bal: u128 = 1_000_000;
        let mut live: Vec<Edge> = edges
            .iter()
            .filter(|edge| {
                !excluded.contains(&edge.channel)
                    && self
                        .runtime
                        .channel_online(edge.sender, edge.receiver, &edge.channel)
            })
            .cloned()
            .collect();
        let direct: BTreeSet<_> = live.iter().map(|e| link(e.sender, e.receiver)).collect();
        let mut pairs: Vec<(usize, usize, usize, Hash256, Hash256)> = Vec::new();
        for (i, e1) in live.iter().enumerate() {
            for (j, e2) in live.iter().enumerate() {
                if i == j {
                    continue;
                }
                for (u1, v1) in [(e1.sender, e1.receiver), (e1.receiver, e1.sender)] {
                    for (u2, v2) in [(e2.sender, e2.receiver), (e2.receiver, e2.sender)] {
                        if v1 == u2 && u1 != v2 && !direct.contains(&link(u1, v2)) {
                            let ok1 = self.runtime.channel(u1, &e1.channel).is_some_and(|st| {
                                st.get_local_balance() >= min_bal
                                    && st.local_tlc_info.enabled
                                    && st.get_funding_transaction_outpoint().is_some()
                            });
                            let ok2 = self.runtime.channel(v1, &e2.channel).is_some_and(|st| {
                                st.get_local_balance() >= min_bal
                                    && st.local_tlc_info.enabled
                                    && st.get_funding_transaction_outpoint().is_some()
                            });
                            if ok1 && ok2 {
                                pairs.push((u1, v1, v2, e1.channel, e2.channel));
                            }
                        }
                    }
                }
            }
        }
        let (payer, relay, payee, ch_up, ch_down) =
            if let Some(&(p, r, t, cu, cd)) = pairs.choose(rng) {
                (p, r, t, cu, cd)
            } else {
                let [p, r, _, t] = core;
                if !self.runtime.node_available(p)
                    || !self.runtime.node_available(r)
                    || !self.runtime.node_available(t)
                    || !self.runtime.link(p, r)
                    || !self.runtime.link(r, t)
                {
                    return Ok(());
                }
                let cu_edge = self.public_edge(p, r, FUNDING_AMOUNT, 0)?;
                let cd_edge = self.public_edge(r, t, FUNDING_AMOUNT, 0)?;
                let cu = cu_edge.channel;
                let cd = cd_edge.channel;
                live.push(cu_edge);
                live.push(cd_edge);
                (p, r, t, cu, cd)
            };
        self.start_watchtowers([payer, relay])?;
        self.start_watchtowers([relay, payee])?;
        self.drain_external_watchtowers()?;
        let preimage = Hash256::from(rng.random::<[u8; 32]>());
        let payment_hash: Hash256 = fnn::fiber_types::HashAlgorithm::CkbHash
            .hash(preimage)
            .into();
        let invoice = self.create_public_hold_invoice(payee, amount, payment_hash)?;
        let up_outpoint = self
            .runtime
            .channel(payer, &ch_up)
            .and_then(|st| st.get_funding_transaction_outpoint())
            .context("double-fc up channel outpoint")?;
        let down_state = self
            .runtime
            .channel(relay, &ch_down)
            .context("double-fc down channel state")?;
        let down_outpoint = down_state
            .get_funding_transaction_outpoint()
            .context("double-fc down channel outpoint")?;
        let relay_fee = amount
            .saturating_mul(down_state.local_tlc_info.tlc_fee_proportional_millionths)
            .div_ceil(1_000_000);
        let final_expiry = fnn::fiber::config::DEFAULT_FINAL_TLC_EXPIRY_DELTA;
        let first_expiry = final_expiry.saturating_add(
            down_state
                .local_tlc_info
                .tlc_expiry_delta
                .max(fnn::fiber::config::DEFAULT_TLC_EXPIRY_DELTA),
        );
        self.runtime.note(format_args!(
            "random double-adjacent-force-close {}->{}->{} up={ch_up} down={ch_down}",
            NAMES[payer], NAMES[relay], NAMES[payee]
        ));
        let sent_reply = self.runtime.request(payer, |reply| {
            FiberActorCommand::SendPaymentWithRouter(
                fnn::fiber::payment::SendPaymentWithRouterCommand {
                    router: vec![
                        fnn::fiber_types::RouterHop {
                            target: self.runtime.peers[relay],
                            channel_outpoint: up_outpoint,
                            amount_received: amount.saturating_add(relay_fee),
                            incoming_tlc_expiry: first_expiry,
                        },
                        fnn::fiber_types::RouterHop {
                            target: self.runtime.peers[payee],
                            channel_outpoint: down_outpoint,
                            amount_received: amount,
                            incoming_tlc_expiry: final_expiry,
                        },
                    ],
                    invoice: Some(invoice),
                    ..Default::default()
                },
                reply,
            )
        })?;
        let sent_resp = self.reply("double-fc SendPaymentWithRouter", sent_reply)?;
        ensure!(sent_resp.payment_hash == payment_hash);

        let received = self.until("random double-fc payee commits hold TLC", |s| {
            use fnn::invoice::InvoiceStore;
            if s.runtime.store(payee)?.get_invoice_status(&payment_hash)
                == Some(fnn::invoice::CkbInvoiceStatus::Received)
            {
                return Ok(Some(true));
            }
            if s.runtime
                .payment_status(payer, payment_hash)
                .is_some_and(|st| st == fnn::fiber::PaymentStatus::Failed)
            {
                return Ok(Some(false));
            }
            Ok(None)
        })?;
        if !received {
            // Drain any in-flight `RevokeAndAckV2` handshake after the payment failed.
            for _ in 0..10 {
                self.step()?;
            }
            return Ok(());
        }
        // Discover the exact two channels carrying the hold TLC (routing may pick another 2-hop relay).
        let (actual_relay, actual_up, actual_down) = {
            let mut found = None;
            for edge in &live {
                for (u, v) in [(edge.sender, edge.receiver), (edge.receiver, edge.sender)] {
                    if v == payee
                        && self
                            .runtime
                            .channel(payee, &edge.channel)
                            .is_some_and(|st| {
                                st.tlc_state
                                    .received_tlcs
                                    .tlcs
                                    .iter()
                                    .any(|t| t.payment_hash == payment_hash)
                            })
                    {
                        for up_edge in &live {
                            if up_edge.channel == edge.channel {
                                continue;
                            }
                            if ((up_edge.sender == payer && up_edge.receiver == u)
                                || (up_edge.receiver == payer && up_edge.sender == u))
                                && self.runtime.channel(u, &up_edge.channel).is_some_and(|st| {
                                    st.tlc_state
                                        .received_tlcs
                                        .tlcs
                                        .iter()
                                        .any(|t| t.payment_hash == payment_hash)
                                })
                            {
                                found = Some((u, up_edge.channel, edge.channel));
                            }
                        }
                    }
                }
            }
            let Some(triple) = found else {
                // Multi-hop (>2 hops) — settle normally and skip double-fc.
                let mut settle_reply = self.runtime.request(payee, |reply| {
                    fnn::fiber::FiberActorCommand::SettleInvoice(payment_hash, preimage, reply)
                })?;
                self.until("settle skipped hold invoice", |_| {
                    crate::scenario::receive(&mut settle_reply)?
                        .transpose()
                        .map_err(|e| anyhow::anyhow!("settle invoice: {e:?}"))
                })?;
                self.until("skipped hold payment succeeds", |s| {
                    Ok((s.runtime.payment_status(payer, payment_hash)
                        == Some(fnn::fiber::PaymentStatus::Success))
                    .then_some(()))
                })?;
                // Drain the final `RevokeAndAckV2` handshake so no pending TLC remains.
                for _ in 0..10 {
                    self.step()?;
                }
                return Ok(());
            };
            triple
        };
        let _ = (relay, ch_up, ch_down);
        self.start_watchtowers([payer, actual_relay])?;
        self.start_watchtowers([actual_relay, payee])?;
        self.until("random double-fc hops clean", |s| {
            let up_clean = s
                .runtime
                .channel(actual_relay, &actual_up)
                .is_some_and(|st| !st.tlc_state.waiting_ack);
            let down_clean = s
                .runtime
                .channel(actual_relay, &actual_down)
                .is_some_and(|st| !st.tlc_state.waiting_ack);
            Ok((up_clean && down_clean).then_some(()))
        })?;
        self.drain_external_watchtowers()?;

        for (node, ch, label) in [
            (payer, actual_up, "random double-fc close upstream"),
            (
                actual_relay,
                actual_down,
                "random double-fc close downstream",
            ),
        ] {
            let close_reply = self.runtime.request(node, |reply| {
                fnn::fiber::FiberActorCommand::ControlFiberChannel(
                    fnn::fiber::channel::ChannelCommandWithId {
                        channel_id: ch,
                        command: fnn::fiber::channel::ChannelCommand::Shutdown(
                            fnn::fiber::channel::ShutdownCommand {
                                close_script: None,
                                fee_rate: None,
                                force: true,
                            },
                            reply,
                        ),
                    },
                )
            })?;
            self.reply(label, close_reply)?;
        }

        self.until("random double-fc both commitment txs confirmed", |s| {
            if s.runtime.elapsed().as_millis().is_multiple_of(50) {
                s.scan_onchain([payer, actual_relay, payee])?;
            }
            let up_ok = s
                .runtime
                .channel(actual_relay, &actual_up)
                .is_some_and(|st| st.is_closed() && st.is_waiting_onchain_settlement());
            let down_ok = s
                .runtime
                .channel(actual_relay, &actual_down)
                .is_some_and(|st| st.is_closed() && st.is_waiting_onchain_settlement())
                && s.runtime
                    .channel(payee, &actual_down)
                    .is_some_and(|st| st.is_closed());
            Ok((up_ok && down_ok).then_some(()))
        })?;

        // Crash the relay's external watchtower before preimage reveal so the preimage lands
        // while the relay watchtower is offline, then restart it to exercise preimage-relay retry.
        // In shared external watchtower mode, payee and relay share the same server, so let payee's
        // preimage land first and then crash/restart the shared server before settlement.
        let shared_ext = self.is_shared_external_watchtower();
        let relay_server = self.tower_server_index(actual_relay);
        let relay_has_ext_tower = self
            .runtime
            .watchtowers
            .as_ref()
            .and_then(|towers| towers.get(relay_server))
            .is_some_and(|t| t.mode == crate::tower::TowerMode::External && *t.enabled.borrow());
        if relay_has_ext_tower && !shared_ext {
            self.runtime.crash_watchtower(relay_server);
            for _ in 0..3 {
                self.step()?;
            }
        }

        let mut settle_reply = self.runtime.request(payee, |reply| {
            fnn::fiber::FiberActorCommand::SettleInvoice(payment_hash, preimage, reply)
        })?;
        self.until("random double-fc payee settles hold invoice", |_| {
            crate::scenario::receive(&mut settle_reply)?
                .transpose()
                .map_err(|e| anyhow::anyhow!("settle invoice: {e:?}"))
        })?;

        if relay_has_ext_tower {
            if shared_ext {
                self.drain_external_watchtowers()?;
                self.runtime.crash_watchtower(relay_server);
            }
            for _ in 0..5 {
                self.step()?;
            }
            self.runtime.restart_watchtower(relay_server);
            self.until("random double-fc external watchtower restarted", |s| {
                Ok(s.tower(relay_server)?
                    .actor
                    .borrow()
                    .is_some()
                    .then_some(()))
            })?;
            self.coverage
                .hit("chaos_double_adjacent_fc_watchtower_restart");
        }

        // Advance past commitment_delay_epoch (~2 CKB epochs = 8h) so watchtowers claim on-chain.
        self.advance_clock_by(2 * 4 * 60 * 60 * 1_000);
        // Exercise dynamic CKB mempool `min_fee_rate` (-1104) rejection + watchtower recovery in Swarm.
        let prev_min_fee_rate = self.runtime.chain.min_fee_rate();
        let fee_rej_before = self.runtime.chain.min_fee_rate_rejections();
        self.runtime.chain.set_min_fee_rate(5_000);
        self.until(
            "Swarm watchtower hits dynamic -1104 min_fee_rate rejection",
            |s| {
                if s.runtime.elapsed().as_millis().is_multiple_of(25) {
                    for n in [payer, actual_relay, payee] {
                        let _ = s.watchtower_check(n);
                    }
                }
                Ok((s.runtime.chain.min_fee_rate_rejections() > fee_rej_before).then_some(()))
            },
        )?;
        self.runtime.chain.set_min_fee_rate(prev_min_fee_rate);
        self.coverage.hit("swarm_dynamic_min_fee_rate_1104");
        self.until("random double-fc both hops settle on-chain", |s| {
            if s.runtime.elapsed().as_millis().is_multiple_of(25) {
                for n in [payer, actual_relay, payee] {
                    let _ = s.watchtower_check(n);
                }
                s.scan_onchain([payer, actual_relay, payee])?;
            }
            let up_done = [payer, actual_relay].into_iter().all(|n| {
                s.runtime.channel(n, &actual_up).is_some_and(|st| {
                    matches!(st.state, fnn::fiber::ChannelState::Closed(_))
                        && !st.is_waiting_onchain_settlement()
                })
            });
            let down_done = [actual_relay, payee].into_iter().all(|n| {
                s.runtime.channel(n, &actual_down).is_some_and(|st| {
                    matches!(st.state, fnn::fiber::ChannelState::Closed(_))
                        && !st.is_waiting_onchain_settlement()
                })
            });
            Ok((up_done && down_done).then_some(()))
        })?;
        self.coverage.hit("chaos_double_adjacent_force_close");
        Ok(())
    }

    /// Seeded Swarm chaos probe exercising RPC-01 (watchtower notification RpcContext spoofing
    /// rejection) and LSP-01 (cross-tenant duplicate payment_hash delivery isolation) on the
    /// active random-seed LSP topology.
    pub(super) fn run_random_lsp_tenant_isolation_and_notify_probe(
        &mut self,
        seed: u64,
        lsp_state: &crate::scenario::lsp::RandomLspState,
        node_count: usize,
    ) -> Result<()> {
        use fnn::fiber::channel::ChannelActorStateStore;
        use fnn::fiber::ChannelState;
        use fnn::fiber_types::{HashAlgorithm, NodeId};
        use fnn::invoice::CkbInvoiceStatus;
        use fnn::lsp::LspServiceMessage;
        use fnn::watchtower::WatchtowerStore;
        use serde_json::json;

        let mut rng = StdRng::seed_from_u64(seed ^ 0x0072_7063_6c73_7031);
        let lsp_node = lsp_state.lsp_node;
        if lsp_state.tenant_ids.is_empty() || !self.runtime.node_available(lsp_node) {
            return Ok(());
        }

        let is_wallet_online = |harness: &crate::harness::Harness, w: usize| {
            harness.wallets.borrow().get(w).is_some_and(|s| s.online)
        };

        // 1. RPC-01 chaos op: tenant with valid token sends standalone + batch watchtower
        //    notifications attempting to spoof NodeId::local() with tenant_scoped=false.
        let attacker_w = if lsp_state.tenant_ids.len() >= 2 {
            1
        } else {
            0
        };
        if !is_wallet_online(&self.runtime, attacker_w) {
            self.runtime.restart_wallet(attacker_w);
            self.wait_wallet_online(attacker_w)?;
        }
        if let Some(attacker_token) = self.wallet_call(attacker_w, |reply| {
            crate::lsp::WalletCommand::CurrentToken { reply }
        })? {
            let host_preimage = Hash256::from(rng.random::<[u8; 32]>());
            let host_hash: Hash256 = HashAlgorithm::CkbHash.hash(host_preimage).into();
            let spoof_preimage = Hash256::from(rng.random::<[u8; 32]>());
            let spoof_hash: Hash256 = HashAlgorithm::CkbHash.hash(spoof_preimage).into();
            {
                let store = self.runtime.store(lsp_node)?;
                store.insert_watch_preimage(NodeId::local(), host_hash, host_preimage);
            }
            let local_ctx = fiber_json_types::RpcContext {
                node_id: NodeId::local().to_string(),
                tenant_scoped: false,
            };
            let standalone = json!({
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
            let resp = self.wallet_call(attacker_w, |reply| crate::lsp::WalletCommand::RawRpc {
                bearer_token: Some(attacker_token.clone()),
                raw_payload: standalone,
                reply,
            })?;
            ensure!(
                resp.trim().is_empty() || resp.trim() == "null",
                "chaos RPC-01: rejected standalone watchtower notification must remain silent per JSON-RPC 2.0 (body={resp:?})"
            );

            let batch = json!([
                {
                    "jsonrpc": "2.0",
                    "method": "create_preimage",
                    "params": [
                        local_ctx,
                        fiber_json_types::CreatePreimageParams {
                            payment_hash: spoof_hash.into(),
                            preimage: spoof_preimage.into(),
                        }
                    ]
                }
            ])
            .to_string();
            let batch_resp =
                self.wallet_call(attacker_w, |reply| crate::lsp::WalletCommand::RawRpc {
                    bearer_token: Some(attacker_token),
                    raw_payload: batch,
                    reply,
                })?;
            ensure!(
                batch_resp.trim().is_empty() || batch_resp.trim() == "null",
                "chaos RPC-01: batch of only rejected watchtower notifications must remain silent per JSON-RPC 2.0 (body={batch_resp:?})"
            );

            let store = self.runtime.store(lsp_node)?;
            ensure!(
                store.get_watch_preimage(&NodeId::local(), &host_hash) == Some(host_preimage),
                "chaos RPC-01: host watchtower preimage mutated by tenant notification"
            );
            ensure!(
                store
                    .get_watch_preimage(&NodeId::local(), &spoof_hash)
                    .is_none(),
                "chaos RPC-01: spoofed watchtower preimage created in host namespace"
            );
            store.remove_watch_preimage(NodeId::local(), host_hash);
            self.coverage.hit("chaos_rpc_watchtower_notify_isolation");
        }

        // 2. LSP-02 chaos op (unconditional — requires zero public payers!): saturate all
        //    `max_active_tenants` (`tenant_ids.len() - 1`, 2 or 3) slots with idle tenants in
        //    seeded LRU order, activate cold `tenant[0]` without manual eviction, verify the exact
        //    LRU tenant is evicted while all MRU tenants & cold stay active, then restore.
        if lsp_state.tenant_ids.len() < 3 {
            return Ok(());
        }
        let victim_w = 1usize;
        let attacker_w = 2usize;
        let victim_id = lsp_state.tenant_ids[victim_w].clone();
        let attacker_id = lsp_state.tenant_ids[attacker_w].clone();
        let cold_id = lsp_state.tenant_ids[0].clone();
        let _ = self.lsp_call(|reply| {
            LspServiceMessage::EvictTenant(cold_id.clone(), reply)
        });
        for w in 1..lsp_state.tenant_ids.len() {
            if !is_wallet_online(&self.runtime, w) {
                self.runtime.restart_wallet(w);
                self.wait_wallet_online(w)?;
            }
        }
        let mut active_order: Vec<_> = lsp_state.tenant_ids[1..].to_vec();
        active_order.shuffle(&mut rng);
        let lru_id = active_order[0].clone();
        let mru_ids = active_order[1..].to_vec();
        for tid in &active_order {
            let _ = self.lsp_call(|reply| LspServiceMessage::EnsureTenant(tid.clone(), reply))?;
            self.wait_tenant_idle(tid)?;
        }

        let _ = self
            .lsp_call(|reply| LspServiceMessage::EnsureTenant(cold_id.clone(), reply))
            .context("chaos LSP-02 VIOLATION: cold tenant blocked by idle active slots")?;
        let statuses = self.lsp_call(LspServiceMessage::ListTenants)?;
        let is_active = |id: &fnn::lsp::TenantId| {
            statuses
                .iter()
                .find(|s| &s.record.tenant_id == id)
                .is_some_and(|s| s.runtime_status == fnn::lsp::TenantRuntimeStatus::Active)
        };
        ensure!(
            !is_active(&lru_id) && mru_ids.iter().all(is_active) && is_active(&cold_id),
            "chaos LSP-02 expected LRU {lru_id} evicted while {mru_ids:?} & {cold_id} active; got {:?}",
            statuses
        );
        // Restore victim & attacker active via automatic LRU eviction of cold_id.
        for tid in &mru_ids {
            let _ = self.lsp_call(|reply| LspServiceMessage::EnsureTenant(tid.clone(), reply))?;
        }
        let _ = self.lsp_call(|reply| LspServiceMessage::EnsureTenant(lru_id.clone(), reply))?;
        self.wait_tenant_idle(&lru_id)?;
        self.coverage.hit("chaos_lsp_active_tenant_lru_eviction");

        // 3. LSP-01 chaos op: two distinct hosted tenants register the SAME payment_hash;
        //    attacker settles a 1-shannon delivery first, then victim receives and settles
        //    its delivery for the same payment_hash without cross-tenant blocking.
        let mut payers = Vec::new();
        for node in 0..node_count {
            if node == lsp_node || !self.runtime.node_available(node) {
                continue;
            }
            if !self.runtime.link(node, lsp_node) {
                continue;
            }
            let has_liquidity = self.runtime.store(node).ok().is_some_and(|store| {
                store.get_all_channel_states().into_iter().any(|ch| {
                    ch.state == ChannelState::ChannelReady
                        && ch.remote_pubkey == self.runtime.peers[lsp_node]
                        && ch.get_local_balance() >= 200 * 100_000_000
                })
            });
            if has_liquidity {
                payers.push(node);
            }
        }
        if payers.len() < 2 {
            // Open a fresh direct channel to `lsp_node` from a connected public peer so the
            // victim's 100 CKB payment always has a guaranteed routable path even after
            // continuous chaos force-closes depleted earlier edges.
            for node in 0..node_count {
                if node == lsp_node
                    || payers.contains(&node)
                    || !self.runtime.node_available(node)
                    || !self.runtime.link(node, lsp_node)
                {
                    continue;
                }
                if self
                    .open_between(
                        node,
                        lsp_node,
                        FUNDING_AMOUNT,
                        super::RELAY_FEE_PPM,
                        true,
                        OpeningFault::None,
                    )
                    .is_ok()
                {
                    self.runtime.sync_gossip()?;
                    payers.push(node);
                    if payers.len() >= 2 {
                        break;
                    }
                }
            }
        }
        if payers.len() < 2 {
            return Ok(());
        }
        let payer_a = payers[0];
        let payer_b = payers[1];
        self.wait_tenant_channel_online(&victim_id, lsp_state.tenant_channels[victim_w])?;
        self.wait_tenant_channel_online(&attacker_id, lsp_state.tenant_channels[attacker_w])?;

        let shared_pre = Hash256::from(rng.random::<[u8; 32]>());
        let shared_hash: Hash256 = HashAlgorithm::CkbHash.hash(shared_pre).into();
        let victim_inv = self.wallet_call(victim_w, |reply| {
            crate::lsp::WalletCommand::CreateHoldInvoice {
                amount: 100 * 100_000_000,
                payment_hash: shared_hash,
                preimage: shared_pre,
                reply,
            }
        })?;
        let attacker_inv = self.wallet_call(attacker_w, |reply| {
            crate::lsp::WalletCommand::CreateHoldInvoice {
                amount: 2_000,
                payment_hash: shared_hash,
                preimage: shared_pre,
                reply,
            }
        })?;

        let _ = self.pay(
            payer_b,
            SendPaymentCommand {
                invoice: Some(attacker_inv.invoice_address),
                ..Default::default()
            },
        )?;
        self.until("chaos LSP-01 attacker receives shared hash", |s| {
            let st = s
                .wallet_invoice_status_from_store(&attacker_id, shared_hash)
                .unwrap_or(None);
            Ok((st == Some(CkbInvoiceStatus::Received)).then_some(()))
        })?;
        self.wallet_call(attacker_w, |reply| {
            crate::lsp::WalletCommand::SettleInvoice {
                payment_hash: shared_hash,
                preimage: shared_pre,
                reply,
            }
        })?;
        self.until("chaos LSP-01 attacker delivery succeeds", |s| {
            Ok(
                (s.runtime.payment_status(payer_b, shared_hash) == Some(PaymentStatus::Success))
                    .then_some(()),
            )
        })?;

        let _ = self.pay(
            payer_a,
            SendPaymentCommand {
                invoice: Some(victim_inv.invoice_address),
                ..Default::default()
            },
        )?;
        self.until(
            "chaos LSP-01 victim receives shared hash after attacker settled",
            |s| {
                if s.runtime.payment_status(payer_a, shared_hash) == Some(PaymentStatus::Failed) {
                    anyhow::bail!(
                        "chaos LSP-01 VIOLATION: victim delivery for {shared_hash} blocked by co-hosted tenant"
                    );
                }
                let st = s
                    .wallet_invoice_status_from_store(&victim_id, shared_hash)
                    .unwrap_or(None);
                Ok((st == Some(CkbInvoiceStatus::Received)).then_some(()))
            },
        )?;
        self.wallet_call(victim_w, |reply| crate::lsp::WalletCommand::SettleInvoice {
            payment_hash: shared_hash,
            preimage: shared_pre,
            reply,
        })?;
        self.until("chaos LSP-01 victim delivery succeeds", |s| {
            let payer_ok =
                s.runtime.payment_status(payer_a, shared_hash) == Some(PaymentStatus::Success);
            let inv_ok = s
                .wallet_invoice_status_from_store(&victim_id, shared_hash)
                .unwrap_or(None)
                == Some(CkbInvoiceStatus::Paid);
            Ok((payer_ok && inv_ok).then_some(()))
        })?;
        self.wait_tenant_idle(&attacker_id)?;
        self.wait_tenant_idle(&victim_id)?;
        self.coverage.hit("chaos_lsp_cross_tenant_duplicate_hash");
        Ok(())
    }

    /// Generalized DIFF-01 chaos op (`peer_shutdown_during_hold_tlc`):
    /// Opens a fresh channel between a seeded core pair, commits a manual hold TLC, has the
    /// payer send cooperative `ShutdownV2` (entering `ShuttingDown(AWAITING_PENDING_TLCS)`),
    /// advances the clock past `tlc.expiry`, asserts `SettleInvoice` rejects and expires the
    /// invoice without persisting the preimage, and verifies `maintain_expiring_received_tlcs`
    /// removes the expired received TLC off-chain.
    pub(super) fn run_random_peer_shutdown_during_hold_tlc(
        &mut self,
        core: [usize; 4],
        rng: &mut impl Rng,
    ) -> Result<()> {
        use fnn::fiber::channel::{
            ChannelCommand, ChannelCommandWithId, ShutdownCommand, DEFAULT_COMMITMENT_FEE_RATE,
        };
        use fnn::fiber::ChannelState;
        use fnn::fiber_types::{InboundTlcStatus, ShuttingDownFlags, TlcStatus};
        use fnn::invoice::PreimageStore;

        let pairs = [(core[0], core[1]), (core[1], core[3]), (core[0], core[2])];
        let &(payer, payee) = pairs.choose(rng).expect("non-empty core pairs");
        if !self.runtime.node_available(payer) || !self.runtime.node_available(payee) {
            return Ok(());
        }
        let ch = self
            .open_between(payer, payee, FUNDING_AMOUNT, 0, false, OpeningFault::None)?
            .channel;
        let funding = self
            .runtime
            .channel(payer, &ch)
            .context("missing payer channel for peer_shutdown_during_hold_tlc")?
            .get_funding_transaction_outpoint()
            .context("missing funding outpoint")?;

        let preimage = Hash256::from(rng.random::<[u8; 32]>());
        let payment_hash: Hash256 = HashAlgorithm::CkbHash.hash(preimage).into();
        let amount = rng.random_range(100..=400) * 100_000_000;
        let invoice = self.create_public_hold_invoice(payee, amount, payment_hash)?;
        self.send_direct_routed_payment(payer, payee, funding, invoice, amount, payment_hash)?;

        self.until(
            "chaos peer_shutdown_during_hold_tlc reaches Received",
            |s| {
                let received = s.runtime.store(payee)?.get_invoice_status(&payment_hash)
                    == Some(CkbInvoiceStatus::Received);
                let committed = s.runtime.channel(payee, &ch).is_some_and(|st| {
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
            .channel(payee, &ch)
            .and_then(|st| {
                st.tlc_state
                    .received_tlcs
                    .tlcs
                    .iter()
                    .find(|t| t.payment_hash == payment_hash)
                    .map(|t| t.expiry)
            })
            .context("missing hold TLC on payee")?;

        let mut shutdown_reply = self.runtime.request(payer, |reply| {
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
        self.until(
            "chaos peer_shutdown_during_hold_tlc shutdown accepted",
            |_| {
                crate::scenario::receive(&mut shutdown_reply)?
                    .transpose()
                    .map_err(|e| anyhow::anyhow!("{e}"))
            },
        )?;

        self.until("chaos payee enters ShuttingDown(AWAITING_PENDING_TLCS)", |s| {
            Ok(s.runtime
                .channel(payee, &ch)
                .is_some_and(|st| {
                    matches!(
                        st.state,
                        ChannelState::ShuttingDown(flags)
                            if flags.contains(ShuttingDownFlags::AWAITING_PENDING_TLCS)
                                && !flags.contains(ShuttingDownFlags::WAITING_COMMITMENT_CONFIRMATION)
                    )
                })
                .then_some(()))
        })?;

        self.advance_clock_past(tlc_expiry + 10_000);
        let mut settle_reply = self.runtime.request(payee, |reply| {
            FiberActorCommand::SettleInvoice(payment_hash, preimage, reply)
        })?;
        let settle_res = self.until("chaos SettleInvoice reply after tlc.expiry", |_| {
            crate::scenario::receive(&mut settle_reply)
        })?;
        ensure!(
            settle_res.is_err(),
            "peer_shutdown_during_hold_tlc: SettleInvoice succeeded after tlc.expiry on ShuttingDown channel {ch}"
        );
        ensure!(
            self.runtime.store(payee)?.get_invoice_status(&payment_hash)
                == Some(CkbInvoiceStatus::Expired),
            "peer_shutdown_during_hold_tlc: expected Expired invoice status"
        );
        ensure!(
            self.runtime
                .store(payee)?
                .get_preimage(&payment_hash)
                .is_none(),
            "peer_shutdown_during_hold_tlc: preimage persisted for expired hold invoice"
        );

        self.until("chaos payee removes expired TLC during ShuttingDown", |s| {
            let cleared = s.runtime.channel(payee, &ch).is_some_and(|st| {
                st.tlc_state
                    .received_tlcs
                    .tlcs
                    .iter()
                    .all(|t| t.payment_hash != payment_hash || t.removed_reason.is_some())
            });
            Ok(cleared.then_some(()))
        })?;

        // Finish closing the channel (cooperatively or via watchtower if the payer's expiry
        // check escalated to force-close) so LivenessOracle/ConsistencyOracle see steady state.
        self.start_watchtowers([payer, payee])?;
        self.advance_clock_by(2 * 4 * 60 * 60 * 1_000);
        self.until(
            "chaos peer_shutdown_during_hold_tlc channel finishes closing",
            |s| {
                if s.runtime.elapsed().as_millis().is_multiple_of(25) {
                    for n in [payer, payee] {
                        let _ = s.watchtower_check(n);
                    }
                    s.scan_onchain([payer, payee])?;
                }
                let done = [payer, payee].into_iter().all(|n| {
                    s.runtime.channel(n, &ch).is_some_and(|st| {
                        matches!(st.state, fnn::fiber::ChannelState::Closed(_))
                            && !st.is_waiting_onchain_settlement()
                    })
                });
                Ok(done.then_some(()))
            },
        )?;
        self.coverage.hit("peer_shutdown_during_hold_tlc");
        Ok(())
    }

    /// Generalized CH-01 chaos op (`cross_asset_tlc_probe`):
    /// Opens a fresh CKB channel between a seeded core pair, creates a UDT invoice on the payee,
    /// and probes the payee with a matching-hash CKB TLC over the CKB channel. Verifies the
    /// payee rejects the wrong-asset TLC and never transitions the UDT invoice out of `Open`.
    pub(super) fn run_random_cross_asset_tlc_probe(
        &mut self,
        core: [usize; 4],
        rng: &mut impl Rng,
    ) -> Result<()> {
        let pairs = [(core[0], core[1]), (core[1], core[3]), (core[0], core[2])];
        let &(payer, payee) = pairs.choose(rng).expect("non-empty core pairs");
        if !self.runtime.node_available(payer) || !self.runtime.node_available(payee) {
            return Ok(());
        }
        let ch_ckb = self
            .open_between(payer, payee, FUNDING_AMOUNT, 0, false, OpeningFault::None)?
            .channel;
        let ckb_funding = self
            .runtime
            .channel(payer, &ch_ckb)
            .context("missing CKB channel for cross_asset_tlc_probe")?
            .get_funding_transaction_outpoint()
            .context("missing CKB funding outpoint")?;

        let udt_script = fnn::ckb::contracts::get_script_by_contract(
            fnn::ckb::contracts::Contract::SimpleUDT,
            &[0x22; 32],
        );
        let preimage = Hash256::from(rng.random::<[u8; 32]>());
        let payment_hash: Hash256 = HashAlgorithm::CkbHash.hash(preimage).into();
        let payment_secret = Hash256::from(rng.random::<[u8; 32]>());
        let amount: u128 = rng.random_range(5_000..=15_000);
        let payee_key = Privkey::from([(payee + 1) as u8; 32]);
        let udt_invoice = InvoiceBuilder::new(Currency::Fibd)
            .amount(Some(amount))
            .payment_hash(payment_hash)
            .payment_secret(payment_secret)
            .allow_mpp(true)
            .udt_type_script(udt_script)
            .payee_pub_key(self.runtime.peers[payee].into())
            .build_with_sign(|msg| SECP256K1.sign_ecdsa_recoverable(msg, &payee_key.0))?;
        let mut add_reply = self.runtime.request(payee, |reply| {
            FiberActorCommand::AddInvoice(udt_invoice, Some(preimage), reply)
        })?;
        self.until("chaos cross_asset_tlc_probe UDT invoice added", |_| {
            crate::scenario::receive(&mut add_reply)?
                .transpose()
                .map_err(Into::into)
        })?;

        let decoy_ckb_invoice = InvoiceBuilder::new(Currency::Fibd)
            .amount(Some(amount))
            .payment_hash(payment_hash)
            .payment_secret(payment_secret)
            .allow_mpp(true)
            .payee_pub_key(self.runtime.peers[payee].into())
            .build_with_sign(|msg| SECP256K1.sign_ecdsa_recoverable(msg, &payee_key.0))?;
        self.send_direct_routed_payment(
            payer,
            payee,
            ckb_funding,
            decoy_ckb_invoice.to_string(),
            amount,
            payment_hash,
        )?;

        self.until(
            "chaos cross_asset_tlc_probe wrong-asset CKB payment fails",
            |s| {
                Ok(
                    (s.runtime.payment_status(payer, payment_hash) == Some(PaymentStatus::Failed))
                        .then_some(()),
                )
            },
        )?;
        ensure!(
            self.runtime.store(payee)?.get_invoice_status(&payment_hash)
                == Some(CkbInvoiceStatus::Open),
            "cross_asset_tlc_probe: UDT invoice unexpectedly settled by CKB TLC"
        );
        self.coverage.hit("cross_asset_tlc_probe");
        Ok(())
    }

    /// Seeded random-order adversarial gossip chaos exercising NET-01..NET-04 invariants:
    /// randomized combinations of `Cursor::max()` ban-bypass + post-ban gossip drop,
    /// unknown-channel `ChannelUpdateLimiter` flood vs honest peer update survival,
    /// and unauthenticated / phantom (wrong-lock & spent-cell) `ChannelAnnouncement` injection.
    pub(super) fn run_random_adversarial_gossip_chaos(&mut self, seed: u64) -> Result<()> {
        use ckb_types::core::{ScriptHashType, TransactionBuilder};
        use ckb_types::packed::{Bytes, CellInput, CellOutput, OutPoint, Script};
        use ckb_types::prelude::*;
        use fnn::ckb::contracts::{get_script_by_contract, Contract};
        use fnn::ckb::tests::test_utils::{MockChainActor, MockChainState, MockCkbChainClient};
        use fnn::fiber::gossip::GossipMessageStore;
        use fnn::fiber::network::{
            get_chain_hash, NetworkActorMessage, PeerDisconnectReason, PublicNetworkCommand,
        };
        use fnn::fiber::types::{
            BroadcastMessage, BroadcastMessagesFilter, BroadcastMessagesFilterResult,
            ChannelAnnouncement, ChannelUpdate, ChannelUpdateChannelFlags,
            ChannelUpdateMessageFlags, Cursor,
        };
        use fnn::fiber::{Pubkey, SchnorrSignature};
        use fnn::fiber_types::{AnnouncedNodeName, FeatureVector, NodeAnnouncement, UdtCfgInfos};
        use fnn::simulation::{
            GossipConfig, GossipMessage, GossipPolicyConfig, GossipService,
            SimulatedChainClientHook, SimulatedGossipTransport, TentacleSessionId,
        };
        use fnn::store::open_store_with_migration;
        use ractor::{Actor, ActorProcessingErr, ActorRef};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex, RwLock};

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

        struct BanCollector(Arc<Mutex<Vec<(Pubkey, PeerDisconnectReason)>>>);
        #[async_trait::async_trait]
        impl Actor for BanCollector {
            type Msg = NetworkActorMessage;
            type State = ();
            type Arguments = ();
            async fn pre_start(
                &self,
                _myself: ActorRef<Self::Msg>,
                _args: Self::Arguments,
            ) -> std::result::Result<Self::State, ActorProcessingErr> {
                Ok(())
            }
            async fn handle(
                &self,
                _myself: ActorRef<Self::Msg>,
                message: Self::Msg,
                _state: &mut Self::State,
            ) -> std::result::Result<(), ActorProcessingErr> {
                if let NetworkActorMessage::PublicCommand(PublicNetworkCommand::DisconnectPeer(
                    peer,
                    reason,
                    reply,
                )) = message
                {
                    self.0.lock().unwrap().push((peer, reason));
                    if let Some(reply) = reply {
                        let _ = reply.send(Ok(()));
                    }
                }
                Ok(())
            }
        }

        #[derive(Debug)]
        struct RpcCounter(Arc<AtomicUsize>);
        #[async_trait::async_trait]
        impl SimulatedChainClientHook for RpcCounter {
            async fn before_client_request(&self, request: &'static str) -> anyhow::Result<()> {
                if request == "get_transaction" {
                    self.0.fetch_add(1, Ordering::SeqCst);
                }
                Ok(())
            }
        }

        let mut rng = StdRng::seed_from_u64(seed ^ 0x676f_7373_6970_6368);
        let mut ops = [0u8, 1, 2];
        ops.shuffle(&mut rng);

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

        let dir = self
            .runtime
            .storage_root
            .join(format!("swarm-gossip-{seed}"));
        std::fs::create_dir_all(&dir)?;
        let _disk =
            crate::sqlite_vfs::SimulatedDisk::new_in_memory(&dir).map_err(|e| anyhow::anyhow!(e))?;
        let store = open_store_with_migration(&dir, true, 0, Box::new(|_| true), Box::new(|_| {}))
            .map_err(|e| anyhow::anyhow!(e))?;

        let mock_chain_state = Arc::new(RwLock::new(MockChainState::new()));
        let get_tx_calls = Arc::new(AtomicUsize::new(0));
        let mut chain_client = MockCkbChainClient::new(mock_chain_state.clone());
        chain_client.simulation_hook = Some(Arc::new(RpcCounter(get_tx_calls.clone())));
        let disconnects = Arc::new(Mutex::new(Vec::new()));

        let rand_key = |rng: &mut StdRng| -> Privkey {
            let mut b = [0u8; 32];
            rng.fill(&mut b);
            b[0] |= 1;
            Privkey::from(b)
        };
        let victim_pk = rand_key(&mut rng).pubkey();
        let honest_pk = rand_key(&mut rng).pubkey();
        let attacker_pk = rand_key(&mut rng).pubkey();
        let bypass_pk = rand_key(&mut rng).pubkey();
        let phantom_pk = rand_key(&mut rng).pubkey();

        let (_sup, _sup_h, _probe, _probe_h, _chain_actor, _chain_h, _svc, handle) =
            rt.block_on(async {
                let (sup, sup_h) = Actor::spawn(None, NoopSup, ()).await?;
                let (probe, probe_h) =
                    Actor::spawn(None, BanCollector(disconnects.clone()), ()).await?;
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
                    Some(probe.clone()),
                    sup.get_cell(),
                    Arc::new(NoopTransport),
                )
                .await;
                Ok::<_, anyhow::Error>((
                    sup,
                    sup_h,
                    probe,
                    probe_h,
                    chain_actor,
                    chain_h,
                    svc,
                    handle,
                ))
            })?;

        let chain_hash = get_chain_hash();
        let now_ms = self.clock_ms();

        for (idx, pk) in [honest_pk, attacker_pk, bypass_pk, phantom_pk]
            .into_iter()
            .enumerate()
        {
            handle
                .peer_connected(pk, TentacleSessionId::from(100 + idx), false)
                .map_err(|e| anyhow::anyhow!(e))?;
        }
        tick_rt(&rt, Duration::from_millis(10));

        for op in ops {
            match op {
                0 => {
                    // Randomized NET-01 limiter flood + honest peer survival check.
                    let n1 = rand_key(&mut rng);
                    let n2 = rand_key(&mut rng);
                    let mut sk = [0u8; 32];
                    rng.fill(&mut sk);
                    sk[0] |= 1;
                    let ckb_kp = secp256k1::Keypair::from_seckey_slice(SECP256K1, &sk)?;
                    let op_honest =
                        OutPoint::new(Hash256::from(rng.random::<[u8; 32]>()).into(), 0);
                    let mut ca = ChannelAnnouncement {
                        node1_signature: None,
                        node2_signature: None,
                        ckb_signature: None,
                        features: 0,
                        chain_hash,
                        channel_outpoint: op_honest.clone(),
                        node1_id: n1.pubkey(),
                        node2_id: n2.pubkey(),
                        ckb_key: ckb_kp.x_only_public_key().0,
                        capacity: FUNDING_AMOUNT,
                        udt_type_script: None,
                    };
                    let msg = ca.message_to_sign();
                    ca.node1_signature = Some(n1.sign(msg));
                    ca.node2_signature = Some(n2.sign(msg));
                    ca.ckb_signature = Some(SchnorrSignature(
                        SECP256K1.sign_schnorr_no_aux_rand(&msg, &ckb_kp),
                    ));
                    store.save_channel_announcement(now_ms.saturating_sub(500), ca);

                    let flood_batches = rng.random_range(3..=6u32);
                    for _ in 0..flood_batches {
                        let msgs = (0..500)
                            .map(|_| {
                                BroadcastMessage::ChannelUpdate(ChannelUpdate {
                                    signature: None,
                                    chain_hash,
                                    channel_outpoint: OutPoint::new(
                                        Hash256::from(rng.random::<[u8; 32]>()).into(),
                                        0,
                                    ),
                                    timestamp: now_ms.saturating_add(1),
                                    message_flags: ChannelUpdateMessageFlags::UPDATE_OF_NODE1,
                                    channel_flags: ChannelUpdateChannelFlags::empty(),
                                    tlc_expiry_delta: 3600,
                                    tlc_minimum_value: 1000,
                                    tlc_fee_proportional_millionths: 100,
                                })
                            })
                            .collect();
                        handle
                            .receive_message(
                                attacker_pk,
                                GossipMessage::BroadcastMessagesFilterResult(
                                    BroadcastMessagesFilterResult { messages: msgs },
                                ),
                            )
                            .map_err(|e| anyhow::anyhow!(e))?;
                    }
                    let ts = now_ms.saturating_add(25);
                    let mut cu = ChannelUpdate {
                        signature: None,
                        chain_hash,
                        channel_outpoint: op_honest.clone(),
                        timestamp: ts,
                        message_flags: ChannelUpdateMessageFlags::UPDATE_OF_NODE1,
                        channel_flags: ChannelUpdateChannelFlags::empty(),
                        tlc_expiry_delta: 3600,
                        tlc_minimum_value: 1000,
                        tlc_fee_proportional_millionths: 200,
                    };
                    cu.signature = Some(n1.sign(cu.message_to_sign()));
                    handle
                        .receive_message(
                            honest_pk,
                            GossipMessage::BroadcastMessagesFilterResult(
                                BroadcastMessagesFilterResult {
                                    messages: vec![BroadcastMessage::ChannelUpdate(cu)],
                                },
                            ),
                        )
                        .map_err(|e| anyhow::anyhow!(e))?;
                    for _ in 0..10 {
                        handle.tick_maintenance().map_err(|e| anyhow::anyhow!(e))?;
                        tick_rt(&rt, Duration::from_millis(50));
                    }
                    ensure!(
                        !disconnects
                            .lock()
                            .unwrap()
                            .iter()
                            .any(|(pk, _)| *pk == honest_pk),
                        "swarm gossip chaos: honest peer wrongfully disconnected"
                    );
                    ensure!(
                        store
                            .get_latest_channel_update(&op_honest, true)
                            .is_some_and(|saved| saved.timestamp == ts),
                        "swarm gossip chaos: honest ChannelUpdate dropped after attacker flood"
                    );
                    self.coverage.hit("swarm_gossip_limiter_chaos");
                }
                1 => {
                    // Randomized NET-02 Cursor::max() ban bypass + post-ban ingress drop.
                    handle
                        .receive_message(
                            bypass_pk,
                            GossipMessage::BroadcastMessagesFilter(BroadcastMessagesFilter {
                                chain_hash,
                                after_cursor: Cursor::max(),
                            }),
                        )
                        .map_err(|e| anyhow::anyhow!(e))?;
                    let dk = rand_key(&mut rng);
                    let na = BroadcastMessage::NodeAnnouncement(NodeAnnouncement::new_signed(
                        AnnouncedNodeName([b'g'; 32]),
                        FeatureVector::default(),
                        Vec::new(),
                        &dk,
                        chain_hash,
                        now_ms.saturating_add(30),
                        0,
                        UdtCfgInfos(Vec::new()),
                        "0.0.0-sw".to_owned(),
                    ));
                    handle
                        .receive_message(
                            bypass_pk,
                            GossipMessage::BroadcastMessagesFilterResult(
                                BroadcastMessagesFilterResult {
                                    messages: vec![na; 1001],
                                },
                            ),
                        )
                        .map_err(|e| anyhow::anyhow!(e))?;
                    for _ in 0..5 {
                        tick_rt(&rt, Duration::from_millis(20));
                    }
                    ensure!(
                        disconnects
                            .lock()
                            .unwrap()
                            .iter()
                            .any(|(pk, r)| *pk == bypass_pk
                                && matches!(r, PeerDisconnectReason::Banned)),
                        "swarm gossip chaos: Cursor::max() bypassed ban disconnection"
                    );
                    let post_k = rand_key(&mut rng);
                    let post_na = NodeAnnouncement::new_signed(
                        AnnouncedNodeName([b'p'; 32]),
                        FeatureVector::default(),
                        Vec::new(),
                        &post_k,
                        chain_hash,
                        now_ms.saturating_add(40),
                        0,
                        UdtCfgInfos(Vec::new()),
                        "0.0.0-pb".to_owned(),
                    );
                    handle
                        .receive_message(
                            bypass_pk,
                            GossipMessage::BroadcastMessagesFilterResult(
                                BroadcastMessagesFilterResult {
                                    messages: vec![BroadcastMessage::NodeAnnouncement(post_na)],
                                },
                            ),
                        )
                        .map_err(|e| anyhow::anyhow!(e))?;
                    for _ in 0..10 {
                        handle.tick_maintenance().map_err(|e| anyhow::anyhow!(e))?;
                        tick_rt(&rt, Duration::from_millis(50));
                    }
                    ensure!(
                        store
                            .get_latest_node_announcement_timestamp(&post_k.pubkey())
                            .is_none(),
                        "swarm gossip chaos: post-ban NodeAnnouncement accepted"
                    );
                    self.coverage.hit("swarm_gossip_ban_gate_chaos");
                }
                _ => {
                    // Randomized NET-03 / NET-04: unsigned CA (0 RPC) + phantom wrong-lock & spent CA.
                    let n1 = rand_key(&mut rng);
                    let n2 = rand_key(&mut rng);
                    let mut sk = [0u8; 32];
                    rng.fill(&mut sk);
                    sk[0] |= 1;
                    let ckb_kp = secp256k1::Keypair::from_seckey_slice(SECP256K1, &sk)?;
                    let unsigned_ca = ChannelAnnouncement {
                        node1_signature: None,
                        node2_signature: None,
                        ckb_signature: None,
                        features: 0,
                        chain_hash,
                        channel_outpoint: OutPoint::new(
                            Hash256::from(rng.random::<[u8; 32]>()).into(),
                            0,
                        ),
                        node1_id: n1.pubkey(),
                        node2_id: n2.pubkey(),
                        ckb_key: ckb_kp.x_only_public_key().0,
                        capacity: FUNDING_AMOUNT,
                        udt_type_script: None,
                    };
                    let rpc_before = get_tx_calls.load(Ordering::SeqCst);
                    handle
                        .receive_message(
                            phantom_pk,
                            GossipMessage::BroadcastMessagesFilterResult(
                                BroadcastMessagesFilterResult {
                                    messages: vec![BroadcastMessage::ChannelAnnouncement(
                                        unsigned_ca,
                                    )],
                                },
                            ),
                        )
                        .map_err(|e| anyhow::anyhow!(e))?;
                    for _ in 0..5 {
                        handle.tick_maintenance().map_err(|e| anyhow::anyhow!(e))?;
                        tick_rt(&rt, Duration::from_millis(50));
                    }
                    ensure!(
                        get_tx_calls.load(Ordering::SeqCst) == rpc_before,
                        "swarm gossip chaos: unsigned CA triggered CKB RPC"
                    );

                    // Spent FundingLock cell must be rejected.
                    let pubkey_hash = &HashAlgorithm::CkbHash
                        .hash(ckb_kp.x_only_public_key().0.serialize())[0..20];
                    let funding_tx = TransactionBuilder::default()
                        .output(
                            CellOutput::new_builder()
                                .capacity(2_000 * 100_000_000u64)
                                .lock(get_script_by_contract(Contract::FundingLock, pubkey_hash))
                                .build(),
                        )
                        .output_data(Bytes::default())
                        .build();
                    let spent_op = OutPoint::new(funding_tx.hash(), 0);
                    let spend_tx = TransactionBuilder::default()
                        .input(CellInput::new(spent_op.clone(), 0))
                        .output(
                            CellOutput::new_builder()
                                .capacity(1_999 * 100_000_000u64)
                                .lock(
                                    Script::new_builder()
                                        .code_hash(Hash256::from([0x77; 32]))
                                        .hash_type(ScriptHashType::Type)
                                        .build(),
                                )
                                .build(),
                        )
                        .output_data(Bytes::default())
                        .build();
                    {
                        let mut st = mock_chain_state.write().unwrap();
                        for tx in [funding_tx, spend_tx] {
                            let h: Hash256 = tx.hash().into();
                            let b = st.txs.len() as u64 + 1;
                            st.txs.insert(
                                h,
                                fnn::ckb::client::GetTxResponse {
                                    transaction: Some(tx),
                                    tx_status: ckb_types::core::tx_pool::TxStatus::Committed(
                                        b,
                                        Hash256::from([0xbc; 32]).into(),
                                        0,
                                    ),
                                },
                            );
                        }
                    }
                    let mut spent_ca = ChannelAnnouncement {
                        node1_signature: None,
                        node2_signature: None,
                        ckb_signature: None,
                        features: 0,
                        chain_hash,
                        channel_outpoint: spent_op.clone(),
                        node1_id: n1.pubkey(),
                        node2_id: n2.pubkey(),
                        ckb_key: ckb_kp.x_only_public_key().0,
                        capacity: 1_000 * 100_000_000,
                        udt_type_script: None,
                    };
                    let m = spent_ca.message_to_sign();
                    spent_ca.node1_signature = Some(n1.sign(m));
                    spent_ca.node2_signature = Some(n2.sign(m));
                    spent_ca.ckb_signature = Some(SchnorrSignature(
                        SECP256K1.sign_schnorr_no_aux_rand(&m, &ckb_kp),
                    ));
                    handle
                        .receive_message(
                            phantom_pk,
                            GossipMessage::BroadcastMessagesFilterResult(
                                BroadcastMessagesFilterResult {
                                    messages: vec![BroadcastMessage::ChannelAnnouncement(spent_ca)],
                                },
                            ),
                        )
                        .map_err(|e| anyhow::anyhow!(e))?;
                    for _ in 0..10 {
                        handle.tick_maintenance().map_err(|e| anyhow::anyhow!(e))?;
                        tick_rt(&rt, Duration::from_millis(50));
                    }
                    ensure!(
                        store.get_latest_channel_announcement(&spent_op).is_none(),
                        "swarm gossip chaos: spent FundingLock CA was accepted"
                    );
                    self.coverage.hit("swarm_gossip_phantom_ca_chaos");

                    // Bug #15 + Bug #16 + PruneStaleGossipMessages verification on real GossipActor:
                    // 1) TryBroadcastMessages must reject unannounced/future-timestamp/wrong-chain ChannelUpdates.
                    let unannounced_op = OutPoint::new(Hash256::from([0x99; 32]).into(), 0);
                    let poison_cu = fnn::fiber::types::ChannelUpdate {
                        signature: None,
                        chain_hash,
                        channel_outpoint: unannounced_op.clone(),
                        timestamp: u64::MAX,
                        message_flags: fnn::fiber::types::ChannelUpdateMessageFlags::UPDATE_OF_NODE1,
                        channel_flags: fnn::fiber::types::ChannelUpdateChannelFlags::empty(),
                        tlc_expiry_delta: 1_000,
                        tlc_minimum_value: 1_000,
                        tlc_fee_proportional_millionths: 1_000,
                    };
                    handle
                        .try_broadcast(vec![
                            fnn::fiber::types::BroadcastMessageWithTimestamp::ChannelUpdate(
                                poison_cu,
                            ),
                        ])
                        .map_err(|e| anyhow::anyhow!(e))?;
                    tick_rt(&rt, Duration::from_millis(20));
                    ensure!(
                        store.get_latest_channel_update(&unannounced_op, true).is_none(),
                        "Bug #15 violation: unannounced/future-ts ChannelUpdate persisted via TryBroadcastMessages"
                    );
                    // 2) Same-millisecond bidirectional ChannelUpdate + T+1 update must not delete opposite direction.
                    let same_ms_op = OutPoint::new(Hash256::from([0xaa; 32]).into(), 0);
                    let mut cu1 = fnn::fiber::types::ChannelUpdate {
                        signature: None,
                        chain_hash,
                        channel_outpoint: same_ms_op.clone(),
                        timestamp: 1_700_000_100_000,
                        message_flags: fnn::fiber::types::ChannelUpdateMessageFlags::UPDATE_OF_NODE1,
                        channel_flags: fnn::fiber::types::ChannelUpdateChannelFlags::empty(),
                        tlc_expiry_delta: 1_000,
                        tlc_minimum_value: 1_000,
                        tlc_fee_proportional_millionths: 1_000,
                    };
                    cu1.signature = Some(n1.sign(cu1.message_to_sign()));
                    let mut cu2 = fnn::fiber::types::ChannelUpdate {
                        signature: None,
                        chain_hash,
                        channel_outpoint: same_ms_op.clone(),
                        timestamp: 1_700_000_100_000,
                        message_flags: fnn::fiber::types::ChannelUpdateMessageFlags::UPDATE_OF_NODE2,
                        channel_flags: fnn::fiber::types::ChannelUpdateChannelFlags::empty(),
                        tlc_expiry_delta: 2_000,
                        tlc_minimum_value: 1_000,
                        tlc_fee_proportional_millionths: 1_000,
                    };
                    cu2.signature = Some(n2.sign(cu2.message_to_sign()));
                    store.save_channel_update(cu1.clone());
                    store.save_channel_update(cu2.clone());
                    let mut cu1_next = cu1.clone();
                    cu1_next.timestamp = 1_700_000_100_001;
                    cu1_next.signature = Some(n1.sign(cu1_next.message_to_sign()));
                    store.save_channel_update(cu1_next);
                    ensure!(
                        store.get_latest_channel_update(&same_ms_op, false).is_some(),
                        "Bug #16 violation: node1 T+1 ChannelUpdate deleted node2's same-ms ChannelUpdate"
                    );
                    // 3) Exercise GossipActorMessage::PruneStaleGossipMessages on real GossipActor.
                    handle
                        .prune_stale(1_700_000_000_000)
                        .map_err(|e| anyhow::anyhow!(e))?;
                    tick_rt(&rt, Duration::from_millis(20));
                    self.coverage.hit("swarm_gossip_try_broadcast_and_prune_hardened");
                }
            }
        }
        Ok(())
    }

    /// Seeded random-order adversarial chaos exercising NET-06, NET-07, and TM-03 invariants:
    /// - NET-06: randomized `max_inbound_peers` + excess inbound peers must retain oldest honest
    ///   inbound peers, evict newest excess peers, and never leak `p2p_peers`/`p2p_peer_features`.
    /// - NET-07: multi-neighbor unaccepted `OpenChannelV2` burst against a random mesh victim must
    ///   keep pending unaccepted offers bounded at `<= 50` without blocking a fresh honest open.
    /// - TM-03: randomized `> u64::MAX` fee rates (`2^64 + delta`, `u128::MAX`) must saturate in
    ///   `ChannelUpdateInfo::from` and be rejected by `GossipService::verify_channel_update`.
    pub(super) fn run_random_network_types_chaos(
        &mut self,
        seed: u64,
        topology: &Topology,
        edges: &[Edge],
    ) -> Result<()> {
        use crate::host::InjectedWireAction;
        use ckb_types::core::{EpochNumberWithFraction, TransactionBuilder};
        use ckb_types::packed::{Bytes, CellOutput, OutPoint, Script};
        use ckb_types::prelude::*;
        use fnn::ckb::contracts::{get_script_by_contract, Contract};
        use fnn::ckb::tests::test_utils::{MockChainActor, MockChainState, MockCkbChainClient};
        use fnn::fiber::channel::{
            DEFAULT_COMMITMENT_FEE_RATE, DEFAULT_FEE_RATE, MAX_TLC_NUMBER_IN_FLIGHT,
            MIN_COMMITMENT_DELAY_EPOCHS,
        };
        use fnn::fiber::config::FiberConfig;
        use fnn::fiber::gossip::GossipMessageStore;
        use fnn::fiber::graph::NetworkGraph;
        use fnn::fiber::network::{
            get_chain_hash, NetworkActor, NetworkActorMessage, NetworkActorStartArguments,
            NetworkServiceEvent, OpenChannelCommand, PeerConnectSource, PublicNetworkCommand,
        };
        use fnn::fiber::types::{
            BroadcastMessage, BroadcastMessagesFilterResult, ChannelAnnouncement, ChannelUpdate,
            ChannelUpdateChannelFlags, ChannelUpdateMessageFlags, FiberMessage, OpenChannelV2,
        };
        use fnn::fiber::{Pubkey, SchnorrSignature};
        use fnn::fiber_types::{ChannelFlags, ChannelTlcInfo, ChannelUpdateInfo};
        use fnn::simulation::{
            GossipConfig, GossipMessage, GossipPolicyConfig, GossipService,
            SimulatedGossipTransport, TaskTracker, TentacleSessionId,
        };
        use fnn::store::open_store_with_migration;
        use ractor::{Actor, ActorProcessingErr, ActorRef};
        use std::sync::{Arc, RwLock};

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

        fn tick_rt(rt: &tokio::runtime::Runtime, dur: Duration) {
            rt.block_on(async {
                tokio::time::sleep(dur).await;
            });
        }

        let mut rng = StdRng::seed_from_u64(seed ^ 0x4e45_5436_3754_4d33);
        let mut ops = [0u8, 1, 2];
        ops.shuffle(&mut rng);

        for op in ops {
            match op {
                0 => {
                    // Generalized NET-06: gate real-socket loopback probe to 25% of seeds with
                    // `excess = 1` so sweeps keep coverage without burning wall-clock every seed.
                    if !domain_rng(seed, b"net06swm").random_ratio(1, 4) {
                        continue;
                    }
                    let max_inbound = rng.random_range(1..=2usize);
                    let excess = 1usize;
                    let total_peers = max_inbound + excess;

                    let rt = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .context("swarm NET-06 runtime")?;
                    let tmp = tempfile::tempdir().context("swarm NET-06 tempdir")?;

                    struct LoopbackNode {
                        pubkey: Pubkey,
                        address: fnn::fiber::Multiaddr,
                        actor: ActorRef<NetworkActorMessage>,
                        task: tokio::task::JoinHandle<()>,
                        events: tokio::sync::mpsc::Receiver<NetworkServiceEvent>,
                        tracker: TaskTracker,
                        _disk: crate::sqlite_vfs::SimulatedDisk,
                    }

                    let spawn_node = |dir: &std::path::Path, budget| -> Result<LoopbackNode> {
                        rt.block_on(async {
                            std::fs::create_dir_all(dir)?;
                            let _disk = crate::sqlite_vfs::SimulatedDisk::new_in_memory(dir)
                                .map_err(|e| anyhow::anyhow!("mem disk failed: {e}"))?;
                            let store = open_store_with_migration(
                                dir,
                                true,
                                0,
                                Box::new(|_| true),
                                Box::new(|_| {}),
                            )
                            .map_err(|e| anyhow::anyhow!("open store failed: {e}"))?;
                            let mock_chain_state = Arc::new(RwLock::new(MockChainState::new()));
                            let chain_client = MockCkbChainClient::new(mock_chain_state.clone());
                            let (chain_actor, _chain_h) =
                                Actor::spawn(None, MockChainActor::new(), (None, mock_chain_state))
                                    .await?;
                            let mut config = FiberConfig::default();
                            config.set_base_dir(dir.to_path_buf());
                            config.configure_simulation_loopback(budget);
                            let kp = config.read_or_generate_secret_key()?;
                            let pk = Privkey::from(
                                <[u8; 32]>::try_from(kp.as_ref()).expect("32-byte key"),
                            )
                            .pubkey();
                            let network_graph = Arc::new(tokio::sync::RwLock::new(
                                NetworkGraph::new(store.clone(), pk, false),
                            ));
                            let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(256);
                            let tracker = TaskTracker::new();
                            let (actor, task) = Actor::spawn(
                                None,
                                NetworkActor::new(
                                    event_tx,
                                    chain_actor,
                                    store,
                                    None,
                                    network_graph,
                                    chain_client,
                                ),
                                NetworkActorStartArguments {
                                    config,
                                    tracker: tracker.clone(),
                                    default_shutdown_script: Script::default(),
                                },
                            )
                            .await?;
                            let addr = tokio::time::timeout(Duration::from_secs(5), async {
                                loop {
                                    match event_rx.recv().await {
                                        Some(NetworkServiceEvent::NetworkStarted(_, addrs, _)) => {
                                            return Ok::<_, anyhow::Error>(
                                                addrs
                                                    .first()
                                                    .context("empty listening addrs")?
                                                    .clone(),
                                            );
                                        }
                                        Some(_) => continue,
                                        None => anyhow::bail!("event channel closed"),
                                    }
                                }
                            })
                            .await
                            .context("wait NetworkStarted")??;
                            Ok(LoopbackNode {
                                pubkey: pk,
                                address: addr,
                                actor,
                                task,
                                events: event_rx,
                                tracker,
                                _disk,
                            })
                        })
                    };

                    let mut target = spawn_node(&tmp.path().join("target"), Some(max_inbound))?;
                    let peers = (0..total_peers)
                        .map(|i| spawn_node(&tmp.path().join(format!("p-{i}")), Some(8)))
                        .collect::<Result<Vec<_>>>()?;
                    let peer_pks: Vec<_> = peers.iter().map(|peer| peer.pubkey).collect();
                    let target_actor = &target.actor;
                    rt.block_on(async {
                        for (i, peer) in peers.iter().enumerate() {
                            peer.actor
                                .send_message(NetworkActorMessage::new_command(
                                    PublicNetworkCommand::ConnectPeer(
                                        target.address.clone(),
                                        false,
                                        PeerConnectSource::Manual,
                                        None,
                                    ),
                                ))
                                .map_err(|e| anyhow::anyhow!("connect failed: {e}"))?;
                            // Observe each inbound connection before dialing the next, preserving
                            // the arrival order that the inbound budget is expected to retain.
                            tokio::time::timeout(Duration::from_secs(5), async {
                                let mut connected = false;
                                let mut evicted = i < max_inbound;
                                while !connected || !evicted {
                                    match target
                                        .events
                                        .recv()
                                        .await
                                        .context("target event channel closed")?
                                    {
                                        NetworkServiceEvent::PeerConnected(key, _)
                                            if key == peer.pubkey =>
                                        {
                                            connected = true;
                                        }
                                        NetworkServiceEvent::PeerDisConnected(key, _)
                                            if key == peer.pubkey =>
                                        {
                                            evicted = true;
                                        }
                                        _ => {}
                                    }
                                }
                                Ok::<_, anyhow::Error>(())
                            })
                            .await
                            .with_context(|| format!("swarm NET-06 peer {i} connect/eviction"))??;
                        }
                        Ok::<_, anyhow::Error>(())
                    })?;

                    let listed = rt.block_on(async {
                        ractor::call!(target_actor, |reply| {
                            NetworkActorMessage::new_command(PublicNetworkCommand::ListPeers(
                                (),
                                reply,
                            ))
                        })
                        .map_err(|e| anyhow::anyhow!("ListPeers RPC failed: {e}"))?
                        .map_err(|e| anyhow::anyhow!("ListPeers error: {e}"))
                    })?;
                    let listed_pks: Vec<Pubkey> = listed.iter().map(|p| p.pubkey).collect();
                    ensure!(
                        listed_pks.len() == max_inbound
                            && peer_pks[..max_inbound]
                                .iter()
                                .all(|pk| listed_pks.contains(pk)),
                        "swarm NET-06: expected oldest {max_inbound} inbound peers retained, got {listed_pks:?}"
                    );
                    for &evicted_pk in &peer_pks[max_inbound..] {
                        let open_res = rt.block_on(async {
                            ractor::call!(target_actor, |reply| {
                                NetworkActorMessage::new_command(FiberActorCommand::OpenChannel(
                                    OpenChannelCommand {
                                        pubkey: evicted_pk,
                                        public: false,
                                        one_way: false,
                                        shutdown_script: None,
                                        funding_amount: FUNDING_AMOUNT,
                                        funding_udt_type_script: None,
                                        commitment_fee_rate: None,
                                        commitment_delay_epoch: None,
                                        funding_fee_rate: None,
                                        tlc_expiry_delta: None,
                                        tlc_min_value: None,
                                        tlc_fee_proportional_millionths: None,
                                        max_tlc_number_in_flight: None,
                                        max_tlc_value_in_flight: None,
                                    },
                                    reply,
                                ))
                            })
                            .map_err(|e| anyhow::anyhow!("OpenChannel call failed: {e}"))
                        })?;
                        ensure!(
                            matches!(
                                open_res,
                                Err(ref err)
                                    if err.contains("not connected")
                                        || err.contains("feature not found")
                            ),
                            "swarm NET-06: evicted peer {evicted_pk:?} leaked in p2p_peers/features: {open_res:?}"
                        );
                    }

                    let nodes = std::iter::once(target).chain(peers);
                    rt.block_on(async {
                        tokio::time::timeout(Duration::from_secs(5), async {
                            let nodes: Vec<_> = nodes.collect();
                            for node in &nodes {
                                node.actor.stop(None);
                                node.tracker.close();
                            }
                            for node in nodes {
                                node.task.await?;
                                node.tracker.wait().await;
                            }
                            Ok::<_, anyhow::Error>(())
                        })
                        .await
                    })
                    .context("swarm NET-06 node shutdown")??;
                    self.coverage.hit("swarm_net06_inbound_eviction_chaos");
                }
                1 => {
                    // Generalized NET-07: flood unaccepted OpenChannelV2 offers from mesh
                    // neighbors into a random victim and verify victim stays bounded (<= 50)
                    // and healthy without starving another neighbor.
                    let victim = topology.core[rng.random_range(0..topology.core.len())];
                    let neighbors: Vec<usize> = topology
                        .links
                        .iter()
                        .filter_map(|&(u, v)| {
                            if u == victim {
                                Some(v)
                            } else if v == victim {
                                Some(u)
                            } else {
                                None
                            }
                        })
                        .filter(|&p| self.runtime.link(p, victim))
                        .collect();
                    if neighbors.len() >= 2 {
                        // Grab a valid PubNonce from any existing channel on the victim.
                        let existing_sample = edges.iter().find_map(|e| {
                            let st = self.runtime.channel(victim, &e.channel)?;
                            let nonce = st
                                .session
                                .remote_nonce
                                .clone()
                                .or_else(|| st.session.bootstrap_remote_nonce.clone())?;
                            Some((
                                nonce,
                                st.get_local_shutdown_script(),
                                st.local_reserved_ckb_amount,
                            ))
                        });
                        if let Some((valid_nonce, shutdown_script, reserved_ckb_amount)) =
                            existing_sample
                        {
                            let chain_hash = get_chain_hash();
                            let commitment_delay_epoch =
                                EpochNumberWithFraction::new(MIN_COMMITMENT_DELAY_EPOCHS, 0, 1)
                                    .full_value();
                            let flood_per_peer = rng.random_range(12..=20usize);
                            let pending_before =
                                self.runtime.nodes.borrow()[victim].pending_channels.len();
                            let mut handles = Vec::new();
                            let mut baselines = Vec::new();
                            for &att in &neighbors {
                                let mut actions = Vec::with_capacity(flood_per_peer);
                                for _ in 0..flood_per_peer {
                                    let mut cid = [0u8; 32];
                                    rng.fill(&mut cid);
                                    let mut pk_seed = [0u8; 32];
                                    rng.fill(&mut pk_seed);
                                    pk_seed[0] |= 1;
                                    let pk = Privkey::from(pk_seed).pubkey();
                                    let msg = OpenChannelV2 {
                                        chain_hash,
                                        channel_id: Hash256::from(cid),
                                        funding_udt_type_script: None,
                                        funding_amount: FUNDING_AMOUNT,
                                        shutdown_script: shutdown_script.clone(),
                                        reserved_ckb_amount,
                                        funding_fee_rate: DEFAULT_FEE_RATE,
                                        commitment_fee_rate: DEFAULT_COMMITMENT_FEE_RATE,
                                        commitment_delay_epoch,
                                        max_tlc_value_in_flight: FUNDING_AMOUNT,
                                        max_tlc_number_in_flight: MAX_TLC_NUMBER_IN_FLIGHT,
                                        funding_pubkey: pk,
                                        tlc_basepoint: pk,
                                        first_per_commitment_point: pk,
                                        second_per_commitment_point: pk,
                                        channel_announcement_nonce: None,
                                        initial_commitment_nonce: valid_nonce.clone(),
                                        channel_flags: ChannelFlags::empty(),
                                        channel_features: 1,
                                    };
                                    actions.push(InjectedWireAction::SendFrame(
                                        FiberMessage::open_channel_v2(msg),
                                    ));
                                }
                                let sent_before =
                                    self.runtime.links[&(att, victim)].injected_sent();
                                let h = Fault::FloodWire {
                                    from: att,
                                    to: victim,
                                    actions,
                                    allow_malformed_disconnect: false,
                                }
                                .inject(&mut self.runtime)?;
                                baselines.push((att, sent_before));
                                handles.push(h);
                            }
                            self.until("swarm NET-07 OpenChannelV2 burst delivered", |s| {
                                let done = baselines.iter().all(|&(att, base)| {
                                    s.runtime.links[&(att, victim)].injected_sent()
                                        >= base + flood_per_peer as u64
                                });
                                Ok(done.then_some(()))
                            })?;
                            for _ in 0..20 {
                                self.step()?;
                            }
                            for h in handles {
                                h.heal(&mut self.runtime);
                            }
                            let pending_delta = self.runtime.nodes.borrow()[victim]
                                .pending_channels
                                .len()
                                .saturating_sub(pending_before);
                            ensure!(
                                pending_delta <= 50,
                                "swarm NET-07: victim {} pending offer delta {} exceeded 50",
                                NAMES[victim],
                                pending_delta
                            );
                            self.coverage.hit("swarm_net07_unaccepted_offer_cap_chaos");
                            // Expire the synthetic unaccepted flood offers so subsequent probes
                            // (e.g. UDT channel open from a neighbor) are not rate-limited by
                            // the per-peer pending offer cap.
                            let offer_ttl_ms = fnn::FiberConfig::default()
                                .funding_timeout_seconds
                                .saturating_add(60)
                                .saturating_mul(1_000);
                            self.advance_clock_by(offer_ttl_ms);
                            let pending_reply = self
                                .runtime
                                .request(victim, FiberActorCommand::GetPendingAcceptChannels)?;
                            let _ =
                                self.reply("prune expired NET-07 flood offers", pending_reply)?;
                        }
                    }
                }
                _ => {
                    // Generalized TM-03: randomized > u64::MAX fee rates must saturate in
                    // ChannelUpdateInfo::from and be rejected by GossipService::verify_channel_update.
                    let overflow_fee = if rng.random_bool(0.5) {
                        (1u128 << 64) + u128::from(rng.random_range(0..=1_000_000u64))
                    } else {
                        u128::MAX
                    };
                    let tlc_info = ChannelTlcInfo {
                        enabled: true,
                        timestamp: 1_000,
                        tlc_expiry_delta: 40,
                        tlc_minimum_value: 1_000,
                        tlc_fee_proportional_millionths: overflow_fee,
                    };
                    ensure!(
                        ChannelUpdateInfo::from(&tlc_info).fee_rate == u64::MAX,
                        "swarm TM-03: ChannelTlcInfo overflow fee {overflow_fee} did not saturate"
                    );

                    let rt = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .start_paused(true)
                        .build()
                        .context("swarm TM-03 runtime")?;
                    let tmp = tempfile::tempdir().context("swarm TM-03 tempdir")?;
                    let _tm03_disk = crate::sqlite_vfs::SimulatedDisk::new_in_memory(tmp.path())
                        .map_err(|e| anyhow::anyhow!("TM-03 mem disk failed: {e}"))?;
                    let store = open_store_with_migration(
                        tmp.path(),
                        true,
                        0,
                        Box::new(|_| true),
                        Box::new(|_| {}),
                    )
                    .map_err(|e| anyhow::anyhow!("open store failed: {e}"))?;
                    let mock_chain_state = Arc::new(RwLock::new(MockChainState::new()));
                    let chain_client = MockCkbChainClient::new(mock_chain_state.clone());

                    let rand_key = |rng: &mut StdRng| -> Privkey {
                        let mut b = [0u8; 32];
                        rng.fill(&mut b);
                        b[0] |= 1;
                        Privkey::from(b)
                    };
                    let victim_pk = rand_key(&mut rng).pubkey();
                    let bad_relay_pk = rand_key(&mut rng).pubkey();
                    let good_relay_pk = rand_key(&mut rng).pubkey();
                    let k1 = rand_key(&mut rng);
                    let k2 = rand_key(&mut rng);
                    let (n1, n2) = if k1.pubkey() < k2.pubkey() {
                        (k1, k2)
                    } else {
                        (k2, k1)
                    };

                    let (_sup, _sup_h, _ca, _ca_h, _svc, handle) = rt.block_on(async {
                        let (sup, sup_h) = Actor::spawn(None, NoopSup, ()).await?;
                        let (ca, ca_h) = Actor::spawn(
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
                            ca.clone(),
                            chain_client.clone(),
                            None,
                            sup.get_cell(),
                            Arc::new(NoopTransport),
                        )
                        .await;
                        Ok::<_, anyhow::Error>((sup, sup_h, ca, ca_h, svc, handle))
                    })?;

                    let mut sk = [0u8; 32];
                    rng.fill(&mut sk);
                    sk[0] |= 1;
                    let ckb_kp = secp256k1::Keypair::from_seckey_slice(SECP256K1, &sk)?;
                    let pkh = &HashAlgorithm::CkbHash
                        .hash(ckb_kp.x_only_public_key().0.serialize())[0..20];
                    let funding_tx = TransactionBuilder::default()
                        .output(
                            CellOutput::new_builder()
                                .capacity(2_000 * 100_000_000u64)
                                .lock(get_script_by_contract(Contract::FundingLock, pkh))
                                .build(),
                        )
                        .output_data(Bytes::default())
                        .build();
                    let live_op = OutPoint::new(funding_tx.hash(), 0);
                    {
                        let h: Hash256 = funding_tx.hash().into();
                        let mut st = mock_chain_state.write().unwrap();
                        st.txs.insert(
                            h,
                            fnn::ckb::client::GetTxResponse {
                                transaction: Some(funding_tx),
                                tx_status: ckb_types::core::tx_pool::TxStatus::Committed(
                                    1,
                                    Hash256::from([0xbd; 32]).into(),
                                    0,
                                ),
                            },
                        );
                    }
                    let chain_hash = get_chain_hash();
                    let now_ms = self.clock_ms();
                    let mut ca = ChannelAnnouncement {
                        node1_signature: None,
                        node2_signature: None,
                        ckb_signature: None,
                        features: 0,
                        chain_hash,
                        channel_outpoint: live_op.clone(),
                        node1_id: n1.pubkey(),
                        node2_id: n2.pubkey(),
                        ckb_key: ckb_kp.x_only_public_key().0,
                        capacity: 2_000 * 100_000_000u128,
                        udt_type_script: None,
                    };
                    let ca_m = ca.message_to_sign();
                    ca.node1_signature = Some(n1.sign(ca_m));
                    ca.node2_signature = Some(n2.sign(ca_m));
                    ca.ckb_signature = Some(SchnorrSignature(
                        SECP256K1.sign_schnorr_no_aux_rand(&ca_m, &ckb_kp),
                    ));
                    handle
                        .peer_connected(bad_relay_pk, TentacleSessionId::from(1), false)
                        .map_err(|e| anyhow::anyhow!(e))?;
                    handle
                        .peer_connected(good_relay_pk, TentacleSessionId::from(2), false)
                        .map_err(|e| anyhow::anyhow!(e))?;
                    tick_rt(&rt, Duration::from_millis(10));
                    handle
                        .receive_message(
                            good_relay_pk,
                            GossipMessage::BroadcastMessagesFilterResult(
                                BroadcastMessagesFilterResult {
                                    messages: vec![BroadcastMessage::ChannelAnnouncement(ca)],
                                },
                            ),
                        )
                        .map_err(|e| anyhow::anyhow!(e))?;
                    for _ in 0..8 {
                        handle.tick_maintenance().map_err(|e| anyhow::anyhow!(e))?;
                        tick_rt(&rt, Duration::from_millis(25));
                    }

                    let mut bad_cu = ChannelUpdate {
                        signature: None,
                        chain_hash,
                        channel_outpoint: live_op.clone(),
                        timestamp: now_ms.saturating_add(1_000),
                        message_flags: ChannelUpdateMessageFlags::UPDATE_OF_NODE1,
                        channel_flags: ChannelUpdateChannelFlags::empty(),
                        tlc_expiry_delta: 40,
                        tlc_minimum_value: 1_000,
                        tlc_fee_proportional_millionths: overflow_fee,
                    };
                    bad_cu.signature = Some(n1.sign(bad_cu.message_to_sign()));
                    ensure!(
                        ChannelUpdateInfo::from(&bad_cu).fee_rate == u64::MAX,
                        "swarm TM-03: ChannelUpdate overflow fee {overflow_fee} did not saturate"
                    );
                    handle
                        .receive_message(
                            bad_relay_pk,
                            GossipMessage::BroadcastMessagesFilterResult(
                                BroadcastMessagesFilterResult {
                                    messages: vec![BroadcastMessage::ChannelUpdate(bad_cu)],
                                },
                            ),
                        )
                        .map_err(|e| anyhow::anyhow!(e))?;
                    for _ in 0..8 {
                        handle.tick_maintenance().map_err(|e| anyhow::anyhow!(e))?;
                        tick_rt(&rt, Duration::from_millis(25));
                    }
                    ensure!(
                        store.get_latest_channel_update(&live_op, true).is_none(),
                        "swarm TM-03: overflow ChannelUpdate (fee={overflow_fee}) was accepted"
                    );

                    let valid_fee = u128::from(rng.random_range(1..=10_000u64));
                    let mut good_cu = ChannelUpdate {
                        signature: None,
                        chain_hash,
                        channel_outpoint: live_op.clone(),
                        timestamp: now_ms.saturating_add(2_000),
                        message_flags: ChannelUpdateMessageFlags::UPDATE_OF_NODE1,
                        channel_flags: ChannelUpdateChannelFlags::empty(),
                        tlc_expiry_delta: 40,
                        tlc_minimum_value: 1_000,
                        tlc_fee_proportional_millionths: valid_fee,
                    };
                    good_cu.signature = Some(n1.sign(good_cu.message_to_sign()));
                    handle
                        .receive_message(
                            good_relay_pk,
                            GossipMessage::BroadcastMessagesFilterResult(
                                BroadcastMessagesFilterResult {
                                    messages: vec![BroadcastMessage::ChannelUpdate(good_cu)],
                                },
                            ),
                        )
                        .map_err(|e| anyhow::anyhow!(e))?;
                    for _ in 0..8 {
                        handle.tick_maintenance().map_err(|e| anyhow::anyhow!(e))?;
                        tick_rt(&rt, Duration::from_millis(25));
                    }
                    ensure!(
                        store
                            .get_latest_channel_update(&live_op, true)
                            .map(|u| u.tlc_fee_proportional_millionths)
                            == Some(valid_fee),
                        "swarm TM-03: valid control ChannelUpdate was not accepted"
                    );
                    self.coverage.hit("swarm_tm03_fee_rate_overflow_chaos");
                }
            }
        }
        Ok(())
    }

    /// Generalized WT-01 / WT-02 Swarm chaos op: on an eligible open CKB channel with BuiltIn
    /// watchtowers, commits an in-flight held HTLC, force-closes from the payer, submits an early
    /// counterparty balance sweep (`0xFE`) leaving the HTLC pending, and then randomly exercises
    /// either:
    /// - WT-01: reveal preimage and verify watchtower claims the pending HTLC before terminal sweep;
    /// - WT-02: submit a combined terminal settlement (`[0x00(preimage), 0xFF]`) and verify the
    ///   payer's watchtower preserves `preimage: Some(P)` and reconciles the payment to `Success`.
    pub(super) fn run_random_watchtower_early_sweep_and_combined_terminal(
        &mut self,
        edges: &[Edge],
        excluded: &[Hash256],
        rng: &mut impl Rng,
    ) -> Result<()> {
        use crate::scenario::receive;
        use fnn::fiber::config::DEFAULT_FINAL_TLC_EXPIRY_DELTA;
        use fnn::fiber::payment::SendPaymentWithRouterCommand;
        use fnn::fiber_types::RouterHop;

        if self.runtime.watchtowers.is_none() {
            return Ok(());
        }
        let mut candidate: Option<(usize, usize, Hash256)> = None;
        for e in edges {
            if excluded.contains(&e.channel) {
                continue;
            }
            let Some(s_st) = self.runtime.channel(e.sender, &e.channel) else {
                continue;
            };
            let Some(r_st) = self.runtime.channel(e.receiver, &e.channel) else {
                continue;
            };
            if !s_st.is_ready()
                || !r_st.is_ready()
                || s_st.funding_udt_type_script.is_some()
                || !self.runtime.channel_online(e.sender, e.receiver, &e.channel)
                || s_st.any_tlc_pending()
                || r_st.any_tlc_pending()
            {
                continue;
            }
            if s_st.get_local_balance() >= 1_000 * 100_000_000 {
                candidate = Some((e.sender, e.receiver, e.channel));
                break;
            }
            if r_st.get_local_balance() >= 1_000 * 100_000_000 {
                candidate = Some((e.receiver, e.sender, e.channel));
                break;
            }
        }
        let Some((payer, payee, channel)) = candidate else {
            return Ok(());
        };
        self.start_watchtowers([payer, payee])?;

        let from = self
            .runtime
            .channel(payer, &channel)
            .context("wt chaos payer channel")?;
        let funding = from
            .get_funding_transaction_outpoint()
            .context("wt chaos funding outpoint")?;
        let amount = (1_000 * 100_000_000).min(from.get_local_balance());
        let mut preimage_bytes = [0u8; 32];
        rng.fill_bytes(&mut preimage_bytes);
        let preimage = Hash256::from(preimage_bytes);
        let payment: Hash256 = HashAlgorithm::CkbHash.hash(preimage).into();
        let payee_key = fnn::fiber::Privkey::from([(payee + 1) as u8; 32]);
        let invoice = InvoiceBuilder::new(Currency::Fibd)
            .amount(Some(amount))
            .payment_hash(payment)
            .payee_pub_key(self.runtime.peers[payee].into())
            .build_with_sign(|message| {
                secp256k1::SECP256K1.sign_ecdsa_recoverable(message, &payee_key.0)
            })?;
        let invoice_string = invoice.to_string();
        let mut add_reply = self.runtime.request(payee, |reply| {
            FiberActorCommand::AddInvoice(invoice, None, reply)
        })?;
        self.until("wt chaos hold invoice recorded", |_| {
            receive(&mut add_reply)?.transpose().map_err(Into::into)
        })?;
        let pay_reply = self.runtime.request(payer, |reply| {
            FiberActorCommand::SendPaymentWithRouter(
                SendPaymentWithRouterCommand {
                    invoice: Some(invoice_string),
                    router: vec![RouterHop {
                        target: self.runtime.peers[payee],
                        channel_outpoint: funding.clone(),
                        amount_received: amount,
                        incoming_tlc_expiry: DEFAULT_FINAL_TLC_EXPIRY_DELTA,
                    }],
                    ..Default::default()
                },
                reply,
            )
        })?;
        ensure!(self.reply("wt chaos send payment", pay_reply)?.payment_hash == payment);

        self.until("wt chaos held TLC committed", |s| {
            let received = s.runtime.nodes.borrow()[payee]
                .node
                .as_ref()
                .and_then(|n| n.store.get_invoice_status(&payment))
                == Some(CkbInvoiceStatus::Received);
            let ready = [payer, payee].into_iter().all(|n| {
                s.runtime
                    .channel(n, &channel)
                    .is_some_and(|st| !st.tlc_state.waiting_ack)
            });
            Ok((received && ready).then_some(()))
        })?;

        self.drain_external_watchtowers()?;
        let commitment = self.confirm_force_close(channel, payer, payee)?;
        let do_combined_terminal = rng.random_bool(0.5);
        let mut server_indices = vec![
            self.tower_server_index(payer),
            self.tower_server_index(payee),
        ];
        server_indices.sort_unstable();
        server_indices.dedup();
        for &idx in &server_indices {
            self.tower(idx)?.enabled.send_replace(false);
        }
        self.advance_clock_by(10_000);

        let (step1_tx, updated_witness) =
            self.submit_counterparty_early_balance_sweep(channel, payer, commitment)?;
        if do_combined_terminal {
            let _step2_tx = if self.runtime.chain.tx_mutator().is_enabled() {
                self.submit_mutated_combined_terminal_settlement(
                    channel,
                    payee,
                    step1_tx,
                    &updated_witness,
                    preimage,
                    rng,
                )?
            } else {
                self.submit_combined_terminal_settlement(
                    channel,
                    payee,
                    step1_tx,
                    &updated_witness,
                    preimage,
                    false,
                )?
            };
        }
        for &idx in &server_indices {
            self.tower(idx)?.enabled.send_replace(true);
        }
        self.until("wt chaos watchtowers restarted", |s| {
            Ok(server_indices
                .iter()
                .all(|&idx| s.tower(idx).is_ok_and(|t| t.actor.borrow().is_some()))
                .then_some(()))
        })?;
        if !do_combined_terminal {
            let mut settle_reply = self.runtime.request(payee, |reply| {
                FiberActorCommand::SettleInvoice(payment, preimage, reply)
            })?;
            self.until("wt chaos preimage revealed", |_| {
                receive(&mut settle_reply)?.transpose().map_err(Into::into)
            })?;
            self.drain_external_watchtowers()?;
        }

        self.until(
            "wt chaos early-sweep/combined-terminal settles and reconciles",
            |s| {
                if s.runtime.elapsed().as_millis().is_multiple_of(50) {
                    s.scan_onchain([payer, payee])?;
                    for &idx in &server_indices {
                        let _ = s.watchtower_check(idx);
                    }
                }
                let settled = s.runtime.chain.commitment_settled(commitment);
                let payer_ok =
                    s.runtime.payment_status(payer, payment) == Some(PaymentStatus::Success);
                let closed = [payer, payee].into_iter().all(|n| {
                    s.runtime.channel(n, &channel).is_some_and(|st| {
                        matches!(st.state, fnn::fiber::ChannelState::Closed(_))
                            && !st.is_waiting_onchain_settlement()
                    })
                });
                Ok((settled && payer_ok && closed).then_some(()))
            },
        )?;
        self.coverage
            .hit("chaos_watchtower_early_sweep_or_combined_terminal");
        Ok(())
    }

    /// Seeded Swarm chaos probe generalizing CH-02 (wrong-asset TLC custom_records poisoning +
    /// hold-invoice onion preimage injection), CH-03 (excessive `commitment_fee_rate` in
    /// `OpenChannelV2`), and CH-04 (oversized peer `close_script` in `ShutdownV2` inflating
    /// initiator fee past local budget).
    pub(super) fn run_random_channel_fee_and_onion_adversarial_probe(
        &mut self,
        edges: &[Edge],
        excluded: &[Hash256],
        core: [usize; 4],
        rng: &mut impl Rng,
    ) -> Result<()> {
        use crate::host::{FrameKindFilter, FrameMatcher};
        use crate::scenario::receive;
        use ckb_types::core::{Capacity, EpochNumberWithFraction, FeeRate};
        use ckb_types::packed::{CellOutput, Script};
        use ckb_types::prelude::{Builder, Entity, Pack};
        use fnn::fiber::channel::{
            ChannelActorStateStore, ChannelCommand, ChannelCommandWithId, ShutdownCommand,
            DEFAULT_FEE_RATE, MAX_TLC_NUMBER_IN_FLIGHT, MIN_COMMITMENT_DELAY_EPOCHS,
        };
        use fnn::fiber::config::DEFAULT_FINAL_TLC_EXPIRY_DELTA;
        use fnn::fiber::network::get_chain_hash;
        use fnn::fiber::payment::SendPaymentWithRouterCommand;
        use fnn::fiber::types::{ChannelFlags, FiberMessage, OpenChannelV2, ShutdownV2};
        use fnn::fiber::{FiberActorCommand, HashAlgorithm, PaymentStatus, Privkey};
        use fnn::fiber_types::{
            AddTlcCommand, PaymentCustomRecords, PaymentHopData, PeeledPaymentOnionPacket,
            RouterHop,
        };
        use fnn::invoice::{
            CkbInvoiceStatus, Currency, InvoiceBuilder, InvoiceStore, PreimageStore,
        };
        use secp256k1::SECP256K1;

        // 1. CH-02 + CH-03 on a live ready CKB edge from the mesh
        if let Some(candidate) = edges.iter().find(|e| {
            !excluded.contains(&e.channel)
                && self
                    .runtime
                    .channel_online(e.sender, e.receiver, &e.channel)
                && self
                    .runtime
                    .channel(e.sender, &e.channel)
                    .is_some_and(|st| {
                        st.is_ready()
                            && st.funding_udt_type_script.is_none()
                            && st.get_local_balance() >= 600 * 100_000_000
                    })
        }) {
            let (payer, payee, channel) = (candidate.sender, candidate.receiver, candidate.channel);
            let payer_state = self
                .runtime
                .channel(payer, &channel)
                .context("ch02/03 chaos payer channel")?;
            let funding = payer_state
                .get_funding_transaction_outpoint()
                .context("ch02/03 chaos funding outpoint")?;
            let valid_nonce = payer_state
                .session
                .remote_nonce
                .clone()
                .or_else(|| payer_state.session.bootstrap_remote_nonce.clone());
            let shutdown_script = payer_state.get_local_shutdown_script();
            let payee_key = Privkey::from([(payee + 1) as u8; 32]);

            // CH-02 Part A: wrong-asset CKB TLC targeting an Open UDT invoice must not persist custom_records.
            let mut p1_bytes = [0u8; 32];
            let mut s1_bytes = [0u8; 32];
            rng.fill_bytes(&mut p1_bytes);
            rng.fill_bytes(&mut s1_bytes);
            let udt_preimage = Hash256::from(p1_bytes);
            let udt_hash: Hash256 = HashAlgorithm::CkbHash.hash(udt_preimage).into();
            let udt_secret = Hash256::from(s1_bytes);
            let udt_amount: u128 = rng.random_range(1_000..=50_000);
            let udt_invoice = InvoiceBuilder::new(Currency::Fibd)
                .amount(Some(udt_amount))
                .payment_hash(udt_hash)
                .payment_secret(udt_secret)
                .udt_type_script(Script::default())
                .payee_pub_key(self.runtime.peers[payee].into())
                .build_with_sign(|msg| SECP256K1.sign_ecdsa_recoverable(msg, &payee_key.0))?;
            let mut add_udt = self.runtime.request(payee, |reply| {
                FiberActorCommand::AddInvoice(udt_invoice, Some(udt_preimage), reply)
            })?;
            self.until("chaos CH-02 add UDT invoice", |_| {
                receive(&mut add_udt)?.transpose().map_err(Into::into)
            })?;
            let decoy_ckb = InvoiceBuilder::new(Currency::Fibd)
                .amount(Some(udt_amount))
                .payment_hash(udt_hash)
                .payment_secret(udt_secret)
                .payee_pub_key(self.runtime.peers[payee].into())
                .build_with_sign(|msg| SECP256K1.sign_ecdsa_recoverable(msg, &payee_key.0))?;
            let poison_records = PaymentCustomRecords {
                data: [(1u32, b"chaos-poisoned-record".to_vec())]
                    .into_iter()
                    .collect(),
            };
            let pay_reply = self.runtime.request(payer, |reply| {
                FiberActorCommand::SendPaymentWithRouter(
                    SendPaymentWithRouterCommand {
                        invoice: Some(decoy_ckb.to_string()),
                        router: vec![RouterHop {
                            target: self.runtime.peers[payee],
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
                self.reply("chaos CH-02 wrong-asset pay", pay_reply)?
                    .payment_hash
                    == udt_hash
            );
            self.until("chaos CH-02 wrong-asset payment fails", |s| {
                Ok(
                    (s.runtime.payment_status(payer, udt_hash) == Some(PaymentStatus::Failed))
                        .then_some(()),
                )
            })?;
            ensure!(
                self.runtime
                    .store(payee)?
                    .get_payment_custom_records(&udt_hash)
                    .is_none(),
                "chaos CH-02 VIOLATION: wrong-asset TLC persisted custom_records"
            );

            // CH-02 Part B: onion-supplied preimage targeting an Open Hold Invoice must be rejected.
            let mut p2_bytes = [0u8; 32];
            rng.fill_bytes(&mut p2_bytes);
            let hold_preimage = Hash256::from(p2_bytes);
            let hold_hash: Hash256 = HashAlgorithm::CkbHash.hash(hold_preimage).into();
            let hold_amount: u128 = 200 * 100_000_000;
            let hold_invoice = InvoiceBuilder::new(Currency::Fibd)
                .amount(Some(hold_amount))
                .payment_hash(hold_hash)
                .payee_pub_key(self.runtime.peers[payee].into())
                .build_with_sign(|msg| SECP256K1.sign_ecdsa_recoverable(msg, &payee_key.0))?;
            let mut add_hold = self.runtime.request(payee, |reply| {
                FiberActorCommand::AddInvoice(hold_invoice, None, reply)
            })?;
            self.until("chaos CH-02 add Hold invoice", |_| {
                receive(&mut add_hold)?.transpose().map_err(Into::into)
            })?;
            let hold_expiry = self.clock_ms() + DEFAULT_FINAL_TLC_EXPIRY_DELTA * 2;
            let mut session_bytes = [0u8; 32];
            rng.fill_bytes(&mut session_bytes);
            session_bytes[0] |= 1;
            let peeled = PeeledPaymentOnionPacket::create(
                Privkey::from(session_bytes),
                vec![
                    PaymentHopData {
                        amount: hold_amount,
                        expiry: hold_expiry,
                        hash_algorithm: HashAlgorithm::CkbHash,
                        next_hop: Some(self.runtime.peers[payee]),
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
            .map_err(|e| anyhow::anyhow!("chaos CH-02 onion: {e:?}"))?;
            let mut add_tlc = self.runtime.request(payer, |reply| {
                FiberActorCommand::ControlFiberChannel(ChannelCommandWithId {
                    channel_id: channel,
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
            let _ = self.until("chaos CH-02 send AddTlc with onion preimage", |_| {
                receive(&mut add_tlc)?
                    .transpose()
                    .map_err(|e| anyhow::anyhow!("{e:?}"))
            })?;
            for _ in 0..30 {
                self.step()?;
            }
            ensure!(
                self.runtime
                    .store(payee)?
                    .get_preimage(&hold_hash)
                    .is_none(),
                "chaos CH-02 VIOLATION: onion preimage persisted for Hold Invoice"
            );
            ensure!(
                !matches!(
                    self.runtime.store(payee)?.get_invoice_status(&hold_hash),
                    Some(CkbInvoiceStatus::Paid)
                ),
                "chaos CH-02 VIOLATION: Hold Invoice auto-settled via onion preimage"
            );
            self.coverage
                .hit("chaos_ch02_pre_validation_and_hold_preimage");

            // CH-03: excessive commitment_fee_rate in OpenChannelV2 must be rejected.
            if let Some(valid_nonce) = valid_nonce {
                let mut cid_bytes = [0u8; 32];
                rng.fill_bytes(&mut cid_bytes);
                let forged_id = Hash256::from(cid_bytes);
                let excessive_rate = rng.random_range(200_000..=50_000_000);
                let forged_open = OpenChannelV2 {
                    chain_hash: get_chain_hash(),
                    channel_id: forged_id,
                    funding_udt_type_script: Some(Script::default()),
                    funding_amount: 10_000,
                    shutdown_script,
                    reserved_ckb_amount: 200 * 100_000_000,
                    funding_fee_rate: DEFAULT_FEE_RATE,
                    commitment_fee_rate: excessive_rate,
                    commitment_delay_epoch: EpochNumberWithFraction::new(
                        MIN_COMMITMENT_DELAY_EPOCHS,
                        0,
                        1,
                    )
                    .full_value(),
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
                let sent_before = self.runtime.links[&(payer, payee)].injected_sent();
                let flood = Fault::FloodWire {
                    from: payer,
                    to: payee,
                    actions: vec![crate::host::InjectedWireAction::SendFrame(
                        FiberMessage::open_channel_v2(forged_open),
                    )],
                    allow_malformed_disconnect: false,
                }
                .inject(&mut self.runtime)?;
                self.until("chaos CH-03 forged OpenChannelV2 delivered", |s| {
                    Ok(
                        (s.runtime.links[&(payer, payee)].injected_sent() > sent_before)
                            .then_some(()),
                    )
                })?;
                flood.heal(&mut self.runtime);
                for _ in 0..25 {
                    self.step()?;
                }
                ensure!(
                    !self.runtime.nodes.borrow()[payee]
                        .pending_channels
                        .contains(&forged_id)
                        && self.runtime.channel(payee, &forged_id).is_none(),
                    "chaos CH-03 VIOLATION: excessive commitment_fee_rate={excessive_rate} accepted"
                );
                self.coverage
                    .hit("chaos_ch03_excessive_commitment_fee_rate");
            }
        }

        // 2. CH-04: open a dedicated CKB channel between core[0] and core[1], initiate shutdown
        //    from core[1], inject an oversized peer ShutdownV2 from core[0], verify rejection,
        //    then close cleanly via real cooperative shutdown to prove recovery.
        let (peer_a, peer_b) = (core[0], core[1]);
        if self.runtime.link(peer_a, peer_b) {
            let ch = self
                .open_between(peer_a, peer_b, FUNDING_AMOUNT, 0, false, OpeningFault::None)?
                .channel;
            let st_b = self
                .runtime
                .channel(peer_b, &ch)
                .context("chaos CH-04 channel state")?;
            if let Some(valid_nonce) = st_b
                .session
                .remote_nonce
                .clone()
                .or_else(|| st_b.session.bootstrap_remote_nonce.clone())
            {
                let local_occupied = CellOutput::new_builder()
                    .lock(st_b.get_local_shutdown_script())
                    .build()
                    .occupied_capacity(Capacity::zero())?
                    .as_u64();
                let local_total_ckb = u64::try_from(st_b.to_local_amount)?
                    .checked_add(st_b.local_reserved_ckb_amount)
                    .context("chaos CH-04 total CKB")?;
                let local_available_max_fee = local_total_ckb
                    .checked_sub(local_occupied)
                    .context("chaos CH-04 available fee")?;

                let bh = Fault::BlackholePeer {
                    from: peer_b,
                    to: peer_a,
                    matcher: FrameMatcher::channel(FrameKindFilter::ShutdownV2, ch),
                }
                .inject(&mut self.runtime)?;

                let mut sd_reply = self.runtime.request(peer_b, |reply| {
                    FiberActorCommand::ControlFiberChannel(ChannelCommandWithId {
                        channel_id: ch,
                        command: ChannelCommand::Shutdown(
                            ShutdownCommand {
                                close_script: None,
                                fee_rate: Some(FeeRate::from_u64(local_available_max_fee)),
                                force: false,
                            },
                            reply,
                        ),
                    })
                })?;
                self.until("chaos CH-04 initiator shutdown", |_| {
                    receive(&mut sd_reply)?
                        .transpose()
                        .map_err(|e| anyhow::anyhow!("{e}"))
                })?;
                self.until("chaos CH-04 local_shutdown_info set", |s| {
                    Ok(s.runtime
                        .channel(peer_b, &ch)
                        .is_some_and(|st| st.local_shutdown_info.is_some())
                        .then_some(()))
                })?;

                let oversized_len = rng.random_range(1_500..=2_500);
                let oversized_script = Script::new_builder()
                    .args(vec![0xAAu8; oversized_len].pack())
                    .build();
                let forged_sd = ShutdownV2 {
                    channel_id: ch,
                    close_script: oversized_script,
                    fee_rate: 0,
                    closing_nonce: valid_nonce,
                };
                let sent_before = self.runtime.links[&(peer_a, peer_b)].injected_sent();
                let flood = Fault::FloodWire {
                    from: peer_a,
                    to: peer_b,
                    actions: vec![crate::host::InjectedWireAction::SendFrame(
                        FiberMessage::shutdown_v2(forged_sd),
                    )],
                    allow_malformed_disconnect: false,
                }
                .inject(&mut self.runtime)?;
                self.until("chaos CH-04 forged ShutdownV2 delivered", |s| {
                    Ok(
                        (s.runtime.links[&(peer_a, peer_b)].injected_sent() > sent_before)
                            .then_some(()),
                    )
                })?;
                flood.heal(&mut self.runtime);
                for _ in 0..25 {
                    self.step()?;
                }
                let after = self
                    .runtime
                    .channel(peer_b, &ch)
                    .context("chaos CH-04 state after forged ShutdownV2")?;
                ensure!(
                    after.remote_shutdown_info.is_none()
                        && after
                            .session
                            .closing
                            .as_ref()
                            .and_then(|c| c.response.as_ref())
                            .is_none(),
                    "chaos CH-04 VIOLATION: oversized peer ShutdownV2 (args={oversized_len}) accepted"
                );
                bh.heal(&mut self.runtime);

                // Briefly cycle the peer link so `ChannelReestablishV2` replays `peer_b`'s
                // previously blackholed `ShutdownV2` to `peer_a` and the channel cooperatively
                // closes cleanly on-chain, proving rejection of the forged frame did not wedge it.
                let disc = Fault::Disconnect(peer_a, peer_b).inject(&mut self.runtime)?;
                self.step()?;
                disc.heal(&mut self.runtime);
                self.until("chaos CH-04 channel cooperatively closes cleanly", |s| {
                    if s.runtime.elapsed().as_millis().is_multiple_of(50) {
                        s.scan_onchain([peer_a, peer_b])?;
                    }
                    Ok([peer_a, peer_b]
                        .into_iter()
                        .all(|n| {
                            s.runtime
                                .channel(n, &ch)
                                .is_some_and(|st| matches!(st.state, fnn::fiber::ChannelState::Closed(_)))
                        })
                        .then_some(()))
                })?;
                self.coverage.hit("chaos_ch04_oversized_peer_close_script");
            }
        }

        Ok(())
    }

    /// Milestone 3: Swarm Variant & State-Space Diversification probe.
    /// Exercises Keysend + custom_records, ONE_WAY channel directionality, private channel routing,
    /// small `max_tlc_number_in_flight`, `--no-lsp` SimpleUDT channel & payment, and real
    /// `ChannelRpcServerImpl::list_channels` JSON-RPC sampling on live Swarm nodes.
    pub(super) fn run_swarm_m3_variant_diversification(
        &mut self,
        edges: &[Edge],
        core: [usize; 4],
        seed: u64,
        lsp: bool,
    ) -> Result<()> {
        use fnn::fiber::network::OpenChannelCommand;
        use fnn::fiber::payment::SendPaymentCommand;
        use fnn::fiber::PaymentStatus;
        use fnn::rpc::channel::{ChannelRpcServer, ChannelRpcServerImpl, ListChannelsParams};

        let mut rng = StdRng::seed_from_u64(seed ^ 0x4d33_5641_5249_414e);

        // 1. Keysend + custom_records over a live Swarm channel (explicit direct router so
        //    gossip lag or disabled sibling channels cannot cause spurious PathFind misses).
        if let Some((edge, funding)) = edges.iter().find_map(|e| {
            if !self
                .runtime
                .channel_online(e.sender, e.receiver, &e.channel)
            {
                return None;
            }
            let st = self.runtime.channel(e.sender, &e.channel)?;
            if st.get_local_balance() < 500_000 {
                return None;
            }
            let funding = st.get_funding_transaction_outpoint()?;
            Some((e, funding))
        }) {
            let mut data = std::collections::HashMap::new();
            data.insert(1u32, vec![0xde, 0xad, 0xbe, 0xef]);
            let ks_reply = self.runtime.request(edge.sender, |reply| {
                FiberActorCommand::SendPaymentWithRouter(
                    fnn::fiber::payment::SendPaymentWithRouterCommand {
                        keysend: Some(true),
                        custom_records: Some(fnn::fiber_types::PaymentCustomRecords { data }),
                        router: vec![fnn::fiber_types::RouterHop {
                            target: self.runtime.peers[edge.receiver],
                            channel_outpoint: funding,
                            amount_received: 100_000,
                            incoming_tlc_expiry: fnn::fiber::config::DEFAULT_FINAL_TLC_EXPIRY_DELTA,
                        }],
                        ..Default::default()
                    },
                    reply,
                )
            })?;
            let ks_hash = self.reply("M3 keysend submit", ks_reply)?.payment_hash;
            let ks_status = self.until("M3 keysend payment terminal", |s| {
                Ok(s.runtime
                    .payment_status(edge.sender, ks_hash)
                    .filter(|st| matches!(st, PaymentStatus::Success | PaymentStatus::Failed)))
            })?;
            ensure!(
                ks_status == PaymentStatus::Success,
                "M3 keysend payment failed: {ks_status:?}"
            );
            self.coverage.hit("swarm_variant_keysend");
        }

        // 2. ONE_WAY channel: forward direction succeeds, reverse direction fails cleanly.
        let [a, b, ..] = core;
        if self.runtime.node_available(a)
            && self.runtime.node_available(b)
            && self.runtime.link(a, b)
        {
            let reply = self.runtime.request(a, |reply| {
                FiberActorCommand::OpenChannel(
                    OpenChannelCommand {
                        pubkey: self.runtime.peers[b],
                        funding_amount: FUNDING_AMOUNT,
                        public: false,
                        one_way: true,
                        shutdown_script: None,
                        funding_udt_type_script: None,
                        commitment_fee_rate: None,
                        commitment_delay_epoch: None,
                        funding_fee_rate: None,
                        tlc_expiry_delta: None,
                        tlc_min_value: None,
                        tlc_fee_proportional_millionths: Some(0),
                        max_tlc_value_in_flight: None,
                        max_tlc_number_in_flight: Some(3),
                    },
                    reply,
                )
            })?;
            let temp = self
                .reply("M3 open ONE_WAY private channel", reply)?
                .channel_id;
            self.until("M3 acceptor receives ONE_WAY offer", |s| {
                Ok(s.runtime.nodes.borrow()[b]
                    .pending_channels
                    .contains(&temp)
                    .then_some(()))
            })?;
            let acc = self.accept_open(b, temp, FUNDING_AMOUNT)?;
            let ow_ch = self.reply("M3 accept ONE_WAY", acc)?.new_channel_id;
            self.until("M3 ONE_WAY channel online", |s| {
                Ok(s.runtime.channel_online(a, b, &ow_ch).then_some(()))
            })?;
            let funding = self
                .runtime
                .channel(a, &ow_ch)
                .context("missing ONE_WAY channel")?
                .get_funding_transaction_outpoint()
                .context("missing ONE_WAY funding outpoint")?;

            // Forward (a -> b) succeeds on ONE_WAY private channel.
            let pre = Hash256::from(rng.random::<[u8; 32]>());
            let hash: Hash256 = HashAlgorithm::CkbHash.hash(pre).into();
            let inv = self.create_public_hold_invoice(b, 50_000, hash)?;
            self.send_direct_routed_payment(a, b, funding.clone(), inv, 50_000, hash)?;
            self.until("M3 ONE_WAY forward reaches Received", |s| {
                Ok((s.runtime.store(b)?.get_invoice_status(&hash)
                    == Some(CkbInvoiceStatus::Received))
                .then_some(()))
            })?;
            let mut settle = self.runtime.request(b, |reply| {
                FiberActorCommand::SettleInvoice(hash, pre, reply)
            })?;
            self.until("M3 ONE_WAY settle", |_| {
                crate::scenario::receive(&mut settle)?
                    .transpose()
                    .map_err(|e| anyhow::anyhow!("settle ONE_WAY: {e:?}"))
            })?;
            self.until("M3 ONE_WAY forward succeeds", |s| {
                Ok(
                    (s.runtime.payment_status(a, hash) == Some(PaymentStatus::Success)
                        && [a, b].into_iter().all(|n| {
                            s.runtime.channel(n, &ow_ch).is_some_and(|st| {
                                !st.any_tlc_pending() && !st.tlc_state.waiting_ack
                            })
                        }))
                    .then_some(()),
                )
            })?;
            self.coverage.hit("swarm_variant_one_way");
            self.coverage.hit("swarm_variant_small_tlc_slots");

            // Genuine 2-hop private-channel `hop_hints` payment (`c -> a (public) -> b (private ow_ch)`)
            // exercising `NetworkGraph::find_path` hop-hint resolution (not `SendPaymentWithRouter`).
            let third_node = (0..self.runtime.peers.len()).find(|&c| {
                c != a
                    && c != b
                    && self.runtime.node_available(c)
                    && self
                        .runtime
                        .store(c)
                        .ok()
                        .is_some_and(|st| {
                            st.get_all_channel_states().into_iter().any(|ch| {
                                ch.state == fnn::fiber::ChannelState::ChannelReady
                                    && ch.is_public()
                                    && ch.get_remote_pubkey() == self.runtime.peers[a]
                                    && ch.get_local_balance() >= 200_000
                            })
                        })
            });
            if let Some(c) = third_node {
                let h_pre = Hash256::from(rng.random::<[u8; 32]>());
                let h_hash: Hash256 = HashAlgorithm::CkbHash.hash(h_pre).into();
                let b_key = Privkey::from([(b + 1) as u8; 32]);
                let h_invoice = InvoiceBuilder::new(Currency::Fibd)
                    .amount(Some(40_000))
                    .payment_hash(h_hash)
                    .payee_pub_key(self.runtime.peers[b].into())
                    .allow_trampoline_routing(true)
                    .build_with_sign(|msg| SECP256K1.sign_ecdsa_recoverable(msg, &b_key.0))?;
                let h_inv = h_invoice.to_string();
                let mut add_inv_reply = self.runtime.request(b, |reply| {
                    FiberActorCommand::AddInvoice(h_invoice, None, reply)
                })?;
                self.until("M3 private hop_hints invoice added", |_| {
                    crate::scenario::receive(&mut add_inv_reply)?
                        .transpose()
                        .map_err(|e| anyhow::anyhow!("add hop_hints invoice: {e:?}"))
                })?;
                let hinted_reply = self.runtime.request(c, |reply| {
                    FiberActorCommand::SendPayment(
                        SendPaymentCommand {
                            invoice: Some(h_inv),
                            hop_hints: Some(vec![fnn::fiber_types::HopHint {
                                pubkey: self.runtime.peers[a],
                                channel_outpoint: funding.clone(),
                                fee_rate: 1_000,
                                tlc_expiry_delta: fnn::fiber::config::DEFAULT_TLC_EXPIRY_DELTA,
                            }]),
                            max_fee_amount: Some(100_000),
                            ..Default::default()
                        },
                        reply,
                    )
                })?;
                if self.reply("M3 private hop_hints submit", hinted_reply).is_ok() {
                    let received = self.until("M3 private hop_hints reaches Received or fails", |s| {
                        if s.runtime.store(b)?.get_invoice_status(&h_hash)
                            == Some(CkbInvoiceStatus::Received)
                        {
                            return Ok(Some(true));
                        }
                        if s.runtime.payment_status(c, h_hash) == Some(PaymentStatus::Failed) {
                            return Ok(Some(false));
                        }
                        Ok(None)
                    })?;
                    if received {
                        let mut settle = self.runtime.request(b, |reply| {
                            FiberActorCommand::SettleInvoice(h_hash, h_pre, reply)
                        })?;
                        self.until("M3 private hop_hints settle", |_| {
                            crate::scenario::receive(&mut settle)?
                                .transpose()
                                .map_err(|e| anyhow::anyhow!("settle hop_hints: {e:?}"))
                        })?;
                        self.until("M3 private hop_hints succeeds", |s| {
                            Ok((s.runtime.payment_status(c, h_hash) == Some(PaymentStatus::Success)
                                && [a, b].into_iter().all(|n| {
                                    s.runtime.channel(n, &ow_ch).is_some_and(|st| {
                                        !st.any_tlc_pending() && !st.tlc_state.waiting_ack
                                    })
                                }))
                            .then_some(()))
                        })?;
                        self.coverage.hit("swarm_variant_private_hinted");
                    }
                }
            }

            // Reverse direction (b -> a) on ONE_WAY channel must be rejected cleanly without
            // closing or corrupting `ow_ch`.
            let rev_pre = Hash256::from(rng.random::<[u8; 32]>());
            let rev_hash: Hash256 = HashAlgorithm::CkbHash.hash(rev_pre).into();
            let rev_inv = self.create_public_hold_invoice(a, 20_000, rev_hash)?;
            let rev_reply = self.runtime.request(b, |reply| {
                FiberActorCommand::SendPaymentWithRouter(
                    fnn::fiber::payment::SendPaymentWithRouterCommand {
                        invoice: Some(rev_inv),
                        router: vec![fnn::fiber_types::RouterHop {
                            target: self.runtime.peers[a],
                            channel_outpoint: funding.clone(),
                            amount_received: 20_000,
                            incoming_tlc_expiry: fnn::fiber::config::DEFAULT_FINAL_TLC_EXPIRY_DELTA,
                        }],
                        ..Default::default()
                    },
                    reply,
                )
            })?;
            if let Ok(resp) = self.reply("M3 ONE_WAY reverse submit", rev_reply) {
                let rev_status = self.until("M3 ONE_WAY reverse fails", |s| {
                    Ok(s.runtime
                        .payment_status(b, resp.payment_hash)
                        .filter(|st| matches!(st, PaymentStatus::Success | PaymentStatus::Failed)))
                })?;
                ensure!(
                    rev_status == PaymentStatus::Failed,
                    "M3 ONE_WAY reverse payment unexpectedly succeeded"
                );
            }
            ensure!(
                self.runtime.channel_online(a, b, &ow_ch),
                "M3 ONE_WAY channel damaged after rejected reverse payment"
            );
            self.coverage.hit("swarm_variant_one_way_reverse_rejected");
        }

        // 2b. Self-rebalance (`allow_self_payment: true`) over either a 2-hop parallel cycle
        //     (`x -> y -> x`) or a mesh cycle (any online node `x` with >= 2 online channels that
        //     each have >= 300_000 local and remote balance, e.g. the diamond core `a-b-d-c-a`).
        let self_pay_node = edges
            .iter()
            .find_map(|e1| {
                if !self
                    .runtime
                    .channel_online(e1.sender, e1.receiver, &e1.channel)
                {
                    return None;
                }
                let st1 = self.runtime.channel(e1.sender, &e1.channel)?;
                if st1.get_local_balance() < 300_000 {
                    return None;
                }
                edges.iter().find_map(|e2| {
                    if e2.channel == e1.channel
                        || e2.sender != e1.receiver
                        || e2.receiver != e1.sender
                        || !self
                            .runtime
                            .channel_online(e2.sender, e2.receiver, &e2.channel)
                    {
                        return None;
                    }
                    let st2 = self.runtime.channel(e2.sender, &e2.channel)?;
                    (st2.get_local_balance() >= 300_000).then_some(e1.sender)
                })
            })
            .or_else(|| {
                // Fallback: find a node that lies on an actual live funded cycle (two distinct
                // neighbors connected by a path of online funded channels avoiding `node`), so
                // heavy chaos force-closes that break the mesh into a tree do not trigger false
                // `no path found` failures.
                let num_nodes = self.runtime.peers.len();
                let mut adj = vec![Vec::<usize>::new(); num_nodes];
                for e in edges {
                    if !self
                        .runtime
                        .channel_online(e.sender, e.receiver, &e.channel)
                    {
                        continue;
                    }
                    let funded = self
                        .runtime
                        .channel(e.sender, &e.channel)
                        .is_some_and(|st| {
                            st.get_local_balance() >= 300_000 && st.get_remote_balance() >= 300_000
                        });
                    if funded {
                        adj[e.sender].push(e.receiver);
                        adj[e.receiver].push(e.sender);
                    }
                }
                (0..num_nodes).find(|&node| {
                    if !self.runtime.node_available(node) || adj[node].len() < 2 {
                        return false;
                    }
                    let neighbors = &adj[node];
                    for (i, &start) in neighbors.iter().enumerate() {
                        let mut visited = vec![false; num_nodes];
                        visited[node] = true;
                        visited[start] = true;
                        let mut queue = std::collections::VecDeque::from([start]);
                        while let Some(curr) = queue.pop_front() {
                            for &next in &adj[curr] {
                                if !visited[next] {
                                    if neighbors[i + 1..].contains(&next) {
                                        return true;
                                    }
                                    visited[next] = true;
                                    queue.push_back(next);
                                }
                            }
                        }
                    }
                    false
                })
            });
        if let Some(x) = self_pay_node {
            let sp_reply = self.runtime.request(x, |reply| {
                FiberActorCommand::SendPayment(
                    SendPaymentCommand {
                        target_pubkey: Some(self.runtime.peers[x]),
                        amount: Some(50_000),
                        keysend: Some(true),
                        allow_self_payment: true,
                        ..Default::default()
                    },
                    reply,
                )
            })?;
            let resp = self.reply("M3 self_payment submit", sp_reply)?;
            let sp_status = self.until("M3 self_payment terminal", |s| {
                Ok(s.runtime
                    .payment_status(x, resp.payment_hash)
                    .filter(|st| matches!(st, PaymentStatus::Success | PaymentStatus::Failed)))
            })?;
            ensure!(
                sp_status == PaymentStatus::Success,
                "M3 self_payment on funded mesh cycle failed unexpectedly: {sp_status:?}"
            );
            self.coverage.hit("swarm_variant_self_payment");
        }

        // 3. Unbind UDT from `if lsp`: when `--no-lsp`, open a real SimpleUDT channel & pay.
        if !lsp
            && self.runtime.node_available(a)
            && self.runtime.node_available(b)
            && self.runtime.link(a, b)
        {
            let udt_script = fnn::ckb::contracts::get_script_by_contract(
                fnn::ckb::contracts::Contract::SimpleUDT,
                &[0x33; 32],
            );
            let reply = self.runtime.request(a, |reply| {
                FiberActorCommand::OpenChannel(
                    OpenChannelCommand {
                        pubkey: self.runtime.peers[b],
                        funding_amount: 100_000,
                        public: true,
                        one_way: false,
                        shutdown_script: None,
                        funding_udt_type_script: Some(udt_script.clone()),
                        commitment_fee_rate: None,
                        commitment_delay_epoch: None,
                        funding_fee_rate: None,
                        tlc_expiry_delta: None,
                        tlc_min_value: None,
                        tlc_fee_proportional_millionths: Some(0),
                        max_tlc_value_in_flight: None,
                        max_tlc_number_in_flight: None,
                    },
                    reply,
                )
            })?;
            let temp = self
                .reply("M3 open --no-lsp UDT channel", reply)?
                .channel_id;
            self.until("M3 acceptor receives UDT offer", |s| {
                Ok(s.runtime.nodes.borrow()[b]
                    .pending_channels
                    .contains(&temp)
                    .then_some(()))
            })?;
            let acc = self.accept_open(b, temp, 100_000)?;
            let udt_ch = self.reply("M3 accept UDT channel", acc)?.new_channel_id;
            self.until("M3 UDT channel online", |s| {
                Ok(s.runtime.channel_online(a, b, &udt_ch).then_some(()))
            })?;
            let pre = Hash256::from(rng.random::<[u8; 32]>());
            let hash: Hash256 = HashAlgorithm::CkbHash.hash(pre).into();
            let payee_key = fnn::fiber::Privkey::from([(b + 1) as u8; 32]);
            let inv = fnn::invoice::InvoiceBuilder::new(fnn::invoice::Currency::Fibd)
                .amount(Some(10_000))
                .payment_preimage(pre)
                .udt_type_script(udt_script.clone())
                .payee_pub_key(payee_key.pubkey().into())
                .build_with_sign(|msg| {
                    secp256k1::SECP256K1.sign_ecdsa_recoverable(msg, &payee_key.0)
                })?;
            self.runtime
                .store(b)?
                .insert_invoice(inv.clone(), Some(pre))?;
            let sent = self.pay(
                a,
                SendPaymentCommand {
                    invoice: Some(inv.to_string()),
                    ..Default::default()
                },
            )?;
            ensure!(sent == hash);
            self.until("M3 --no-lsp UDT payment succeeds", |s| {
                Ok(
                    (s.runtime.payment_status(a, hash) == Some(PaymentStatus::Success)
                        && [a, b].into_iter().all(|n| {
                            s.runtime.channel(n, &udt_ch).is_some_and(|st| {
                                !st.any_tlc_pending() && !st.tlc_state.waiting_ack
                            })
                        }))
                    .then_some(()),
                )
            })?;
            self.coverage.hit("swarm_variant_udt_no_lsp");
        }

        // 4. Sample real JSON-RPC `ChannelRpcServerImpl::list_channels` (unfiltered + peer-filtered
        //    with `include_closed: true`) and `InvoiceRpcServerImpl` (`new_invoice` -> `get_invoice`
        //    -> `parse_invoice` -> `list_invoices`) on live Swarm node `a`.
        if self.runtime.node_available(a) {
            use fnn::rpc::invoice::{
                GetInvoiceParams, InvoiceRpcServer, InvoiceRpcServerImpl, ListInvoicesParams,
                NewInvoiceParams, ParseInvoiceParams,
            };
            fn poll_ready_rpc<T, E: std::fmt::Debug>(
                fut: impl std::future::Future<Output = std::result::Result<T, E>>,
                label: &str,
            ) -> Result<T> {
                let waker = std::task::Waker::noop();
                let mut cx = std::task::Context::from_waker(waker);
                let mut pinned = std::pin::pin!(fut);
                match pinned.as_mut().poll(&mut cx) {
                    std::task::Poll::Ready(Ok(val)) => Ok(val),
                    std::task::Poll::Ready(Err(err)) => {
                        anyhow::bail!("Swarm RPC probe `{label}` returned error: {err:?}")
                    }
                    std::task::Poll::Pending => {
                        anyhow::bail!("Swarm RPC probe `{label}` unexpectedly yielded Pending")
                    }
                }
            }

            let store = self.runtime.store(a)?;
            if let Some(actor) = self
                .runtime
                .nodes
                .borrow()
                .get(a)
                .and_then(|s| s.node.as_ref())
                .map(|n| n.actor.clone())
            {
                let rpc = ChannelRpcServerImpl::new(actor.clone(), store.clone());
                let ext = jsonrpsee::Extensions::new();

                let res = poll_ready_rpc(
                    rpc.list_channels(
                        &ext,
                        ListChannelsParams {
                            pubkey: None,
                            include_closed: Some(false),
                            only_pending: Some(false),
                        },
                    ),
                    "list_channels(unfiltered)",
                )?;
                ensure!(
                    !res.channels.is_empty(),
                    "M3 list_channels returned empty on active Swarm node"
                );
                self.coverage.hit("swarm_variant_rpc_list_channels");

                let peer_b: fiber_json_types::Pubkey = self.runtime.peers[b].into();
                let filtered = poll_ready_rpc(
                    rpc.list_channels(
                        &ext,
                        ListChannelsParams {
                            pubkey: Some(peer_b),
                            include_closed: Some(true),
                            only_pending: Some(false),
                        },
                    ),
                    "list_channels(peer_b)",
                )?;
                ensure!(
                    filtered.channels.iter().all(|ch| ch.pubkey == peer_b),
                    "list_channels(pubkey=peer_b) returned channel for another peer"
                );
                self.coverage
                    .hit("swarm_variant_rpc_list_channels_filtered");

                let inv_rpc = InvoiceRpcServerImpl::new(store, Some(actor), None);
                let probe_preimage: fiber_json_types::Hash256 =
                    Hash256::from(rng.random::<[u8; 32]>()).into();
                let created = poll_ready_rpc(
                    inv_rpc.new_invoice(
                        &ext,
                        NewInvoiceParams {
                            amount: 50_000,
                            description: Some("swarm-rpc-probe".to_owned()),
                            currency: fiber_json_types::Currency::Fibt,
                            payment_preimage: Some(probe_preimage),
                            payment_hash: None,
                            expiry: Some(3600),
                            fallback_address: None,
                            final_expiry_delta: None,
                            udt_type_script: None,
                            hash_algorithm: None,
                            allow_mpp: None,
                            allow_trampoline_routing: None,
                        },
                    ),
                    "new_invoice",
                )?;
                let created_hash = created.invoice.data.payment_hash;
                let fetched = poll_ready_rpc(
                    inv_rpc.get_invoice(
                        &ext,
                        GetInvoiceParams {
                            payment_hash: created_hash,
                            tenant_id: None,
                        },
                    ),
                    "get_invoice",
                )?;
                ensure!(
                    fetched.status == fiber_json_types::CkbInvoiceStatus::Open,
                    "new_invoice RPC probe expected Open status, got {:?}",
                    fetched.status
                );
                let parsed = poll_ready_rpc(
                    inv_rpc.parse_invoice(ParseInvoiceParams {
                        invoice: created.invoice_address,
                    }),
                    "parse_invoice",
                )?;
                ensure!(
                    parsed.invoice.data.payment_hash == created_hash,
                    "parse_invoice RPC probe payment_hash mismatch"
                );
                let mut after = None;
                let mut found_created = false;
                for _ in 0..64 {
                    let listed = poll_ready_rpc(
                        inv_rpc.list_invoices(
                            &ext,
                            ListInvoicesParams {
                                statuses: Some(vec![fiber_json_types::CkbInvoiceStatus::Open]),
                                limit: Some(100),
                                after,
                                created_at_start: None,
                                created_at_end: None,
                                tenant_id: None,
                            },
                        ),
                        "list_invoices",
                    )?;
                    if listed
                        .invoices
                        .iter()
                        .any(|inv| inv.invoice.data.payment_hash == created_hash)
                    {
                        found_created = true;
                        break;
                    }
                    if listed.invoices.is_empty() || listed.last_cursor == after {
                        break;
                    }
                    after = listed.last_cursor;
                }
                ensure!(
                    found_created,
                    "list_invoices RPC probe missed freshly created invoice {created_hash}"
                );
                self.coverage.hit("swarm_variant_rpc_invoice_lifecycle");
            }
        }

        // 5. 2-hop Trampoline (`trampoline_hops.len() == 2`) on the live mesh:
        //    find a 3-hop funded public path `s -> t1 -> t2 -> r` and route an explicit
        //    2-hop trampoline payment through `[t1, t2]`.
        {
            let num_nodes = self.runtime.peers.len();
            let has_funded_pub = |u: usize, v: usize| -> bool {
                u != v
                    && self.runtime.node_available(u)
                    && self.runtime.node_available(v)
                    && self.runtime.link(u, v)
                    && self.runtime.store(u).ok().is_some_and(|st| {
                        st.get_all_channel_states().into_iter().any(|ch| {
                            ch.state == fnn::fiber::ChannelState::ChannelReady
                                && ch.is_public()
                                && ch.local_tlc_info.enabled
                                && ch.local_tlc_info.tlc_minimum_value <= 40_000
                                && ch.get_remote_pubkey() == self.runtime.peers[v]
                                && ch.get_local_balance() >= 200_000
                        })
                    })
            };
            let mut quad = None;
            'search: for s in 0..num_nodes {
                for t1 in 0..num_nodes {
                    if !has_funded_pub(s, t1) {
                        continue;
                    }
                    for t2 in 0..num_nodes {
                        if t2 == s || !has_funded_pub(t1, t2) {
                            continue;
                        }
                        for r in 0..num_nodes {
                            if r == s || r == t1 || !has_funded_pub(t2, r) {
                                continue;
                            }
                            quad = Some((s, t1, t2, r));
                            break 'search;
                        }
                    }
                }
            }
            if let Some((s, t1, t2, r)) = quad {
                let t_pre = Hash256::from(rng.random::<[u8; 32]>());
                let t_hash: Hash256 = HashAlgorithm::CkbHash.hash(t_pre).into();
                let r_key = Privkey::from([(r + 1) as u8; 32]);
                let t_invoice = InvoiceBuilder::new(Currency::Fibd)
                    .amount(Some(40_000))
                    .payment_hash(t_hash)
                    .payee_pub_key(self.runtime.peers[r].into())
                    .allow_trampoline_routing(true)
                    .build_with_sign(|msg| SECP256K1.sign_ecdsa_recoverable(msg, &r_key.0))?;
                let t_inv_str = t_invoice.to_string();
                let mut add_reply = self.runtime.request(r, |reply| {
                    FiberActorCommand::AddInvoice(t_invoice, Some(t_pre), reply)
                })?;
                self.until("M3 2-hop trampoline invoice added", |_| {
                    crate::scenario::receive(&mut add_reply)?
                        .transpose()
                        .map_err(|e| anyhow::anyhow!("add trampoline invoice: {e:?}"))
                })?;
                let pay_reply = self.runtime.request(s, |reply| {
                    FiberActorCommand::SendPayment(
                        SendPaymentCommand {
                            invoice: Some(t_inv_str),
                            trampoline_hops: Some(vec![
                                self.runtime.peers[t1],
                                self.runtime.peers[t2],
                            ]),
                            max_fee_amount: Some(100_000),
                            ..Default::default()
                        },
                        reply,
                    )
                })?;
                if self.reply("M3 2-hop trampoline submit", pay_reply).is_ok() {
                    let status = self.until("M3 2-hop trampoline terminal", |drv| {
                        Ok(drv
                            .runtime
                            .payment_status(s, t_hash)
                            .filter(|st| {
                                matches!(st, PaymentStatus::Success | PaymentStatus::Failed)
                            }))
                    })?;
                    if status == PaymentStatus::Success {
                        self.coverage.hit("swarm_variant_trampoline_2hop");
                    }
                }
            }
        }

        // 6. Live backup-restored `ChannelState::Stale` peer reconnect + remote force-close
        //    reconciliation (verifying Prod Bug #13): restored stale node must remain quarantined
        //    from broadcasting any local commitment, yet cleanly observe the live peer's on-chain
        //    force-close via `CheckChannelsShutdown` and converge both sides to `Closed`.
        if self.runtime.watchtowers.is_some()
            && self.runtime.node_available(a)
            && self.runtime.node_available(b)
            && self.runtime.link(a, b)
        {
            if let Ok(stale_edge) = self.public_edge(a, b, FUNDING_AMOUNT, 0) {
                let stale_ch = stale_edge.channel;
                let stale_funding_tx = stale_edge.funding_tx;
                let pre = Hash256::from(rng.random::<[u8; 32]>());
                let hash: Hash256 = HashAlgorithm::CkbHash.hash(pre).into();
                let inv = self.create_public_hold_invoice(b, 20_000, hash)?;
                if let Some(op) = self
                    .runtime
                    .channel(a, &stale_ch)
                    .and_then(|st| st.get_funding_transaction_outpoint())
                {
                    let _ = self.send_direct_routed_payment(a, b, op, inv, 20_000, hash);
                    let _ = self.until("stale probe payment Received", |s| {
                        Ok((s.runtime.store(b)?.get_invoice_status(&hash)
                            == Some(CkbInvoiceStatus::Received))
                        .then_some(()))
                    });
                    if let Ok(mut settle) = self.runtime.request(b, |reply| {
                        FiberActorCommand::SettleInvoice(hash, pre, reply)
                    }) {
                        let _ = self.until("stale probe settle", |_| {
                            crate::scenario::receive(&mut settle)?
                                .transpose()
                                .map_err(|e| anyhow::anyhow!("stale settle: {e:?}"))
                        });
                    }
                    let _ = self.until("stale probe payment settled", |s| {
                        Ok((s.runtime.payment_status(a, hash) == Some(PaymentStatus::Success)
                            && [a, b].into_iter().all(|n| {
                                s.runtime.channel(n, &stale_ch).is_some_and(|st| {
                                    !st.any_tlc_pending() && !st.tlc_state.waiting_ack
                                })
                            }))
                        .then_some(()))
                    });
                }

                self.runtime.crash(a);
                {
                    let store_a = self.runtime.reopen_offline_store(a)?;
                    if let Some(mut st) = store_a.get_channel_actor_state(&stale_ch) {
                        st.state = fnn::fiber::ChannelState::Stale;
                        store_a.insert_channel_actor_state(st);
                    }
                }
                self.runtime.invalidate_pre_crash_recovery_expectation(a);
                self.runtime.invalidate_shadow_channel(a, &stale_ch);
                self.runtime.restart(a);
                self.until("stale node A restarted and linked to B", |s| {
                    Ok((s.runtime.node_available(a) && s.runtime.link(a, b)).then_some(()))
                })?;
                ensure!(
                    self.runtime.chain.funding_spend(stale_funding_tx).is_none(),
                    "quarantined Stale node A unexpectedly broadcast a close tx for {stale_ch}"
                );
                let mut fc_reply = self.runtime.request(b, |reply| {
                    FiberActorCommand::ControlFiberChannel(
                        fnn::fiber::channel::ChannelCommandWithId {
                            channel_id: stale_ch,
                            command: fnn::fiber::channel::ChannelCommand::Shutdown(
                                fnn::fiber::channel::ShutdownCommand {
                                    close_script: None,
                                    fee_rate: None,
                                    force: true,
                                },
                                reply,
                            ),
                        },
                    )
                })?;
                self.until("stale probe B force-close accepted", |_| {
                    crate::scenario::receive(&mut fc_reply)?
                        .transpose()
                        .map_err(|e| anyhow::anyhow!("stale B force-close: {e}"))
                })?;
                let commitment = self.until("stale probe B commitment confirmed", |s| {
                    Ok(s.runtime.chain.funding_spend(stale_funding_tx))
                })?;
                self.scan_onchain([a, b])?;
                let _spend = self.finish_onchain_close([a, b], stale_ch, commitment)?;
                self.coverage
                    .hit("stale_backup_remote_force_close_reconciles");
            }
        }

        Ok(())
    }

    /// Bug #14 live swarm probe: when a mid-hop relay raises its outgoing channel fee via
    /// `UpdateChannel` while gossip from the relay is blocked, a 2-hop payment whose first attempt
    /// uses the stale fee receives `RemoveTlcFail(FeeInsufficient)` carrying the relay's signed
    /// `ChannelUpdate`. `PaymentActor::handle_remove_tlc_event` MUST apply that embedded update via
    /// `update_graph_with_tlc_fail` -> `BroadcastMessages` so the payer's gossip store learns the
    /// updated `fee_rate` without any gossip packet from the relay.
    pub(super) fn run_random_midhop_dynamic_channel_update_probe(
        &mut self,
        edges: &[Edge],
        excluded: &[Hash256],
        core: [usize; 4],
        rng: &mut impl Rng,
    ) -> Result<()> {
        use fnn::fiber::gossip::GossipMessageStore;

        const AMOUNT: u128 = 1_000_000;
        let min_bal = 20_000_000u128;

        let live: Vec<&Edge> = edges
            .iter()
            .filter(|e| {
                !excluded.contains(&e.channel)
                    && self.runtime.channel_online(e.sender, e.receiver, &e.channel)
            })
            .collect();

        // Find a 2-hop path `payer -> relay -> payee` with sufficient balance on both hops.
        let mut candidates: Vec<(usize, usize, usize, Hash256, Hash256)> = Vec::new();
        for e1 in &live {
            for e2 in &live {
                if e1.channel == e2.channel {
                    continue;
                }
                for (u1, v1) in [(e1.sender, e1.receiver), (e1.receiver, e1.sender)] {
                    for (u2, v2) in [(e2.sender, e2.receiver), (e2.receiver, e2.sender)] {
                        if v1 == u2
                            && u1 != v2
                            && self.runtime.channel(u1, &e1.channel).is_some_and(|st| {
                                st.get_local_balance() >= min_bal && st.local_tlc_info.enabled
                            })
                            && self.runtime.channel(v1, &e2.channel).is_some_and(|st| {
                                st.get_local_balance() >= min_bal && st.local_tlc_info.enabled
                            })
                        {
                            candidates.push((u1, v1, v2, e1.channel, e2.channel));
                        }
                    }
                }
            }
        }
        self.runtime.sync_gossip()?;
        candidates.shuffle(rng);
        let mut selected = None;
        for cand in candidates {
            let (payer, relay, payee, ch1, ch2) = cand;
            let (Some(st1), Some(st2)) = (
                self.runtime.channel(payer, &ch1),
                self.runtime.channel(relay, &ch2),
            ) else {
                continue;
            };
            let (Some(op1), Some(op2)) = (
                st1.get_funding_transaction_outpoint(),
                st2.get_funding_transaction_outpoint(),
            ) else {
                continue;
            };
            let relay_pk = self.runtime.peers[relay];
            let payee_pk = self.runtime.peers[payee];
            let build_reply = self.runtime.request(payer, |reply| {
                FiberActorCommand::BuildPaymentRouter(
                    fnn::fiber::network::BuildRouterCommand {
                        amount: Some(AMOUNT),
                        udt_type_script: None,
                        hops_info: vec![
                            fnn::fiber::network::HopRequire {
                                pubkey: relay_pk,
                                channel_outpoint: Some(op1.clone()),
                            },
                            fnn::fiber::network::HopRequire {
                                pubkey: payee_pk,
                                channel_outpoint: Some(op2.clone()),
                            },
                        ],
                        final_tlc_expiry_delta: None,
                    },
                    reply,
                )
            })?;
            if let Ok(res) = self.reply("midhop probe BuildPaymentRouter", build_reply) {
                if res.router_hops.len() == 2 {
                    selected = Some((
                        payer,
                        relay,
                        payee,
                        ch1,
                        ch2,
                        op1,
                        op2,
                        st2.local_tlc_info.tlc_fee_proportional_millionths,
                        res.router_hops,
                    ));
                    break;
                }
            }
        }
        let (payer, relay, payee, _ch1, ch2, _op1, op2, orig_fee_rate, stale_hops) =
            if let Some(found) = selected {
                found
            } else {
                let [a, b, _, d] = core;
                let e1 = self.open_between(
                    a,
                    b,
                    FUNDING_AMOUNT,
                    super::RELAY_FEE_PPM,
                    true,
                    OpeningFault::None,
                )?;
                let e2 = self.open_between(
                    b,
                    d,
                    FUNDING_AMOUNT,
                    super::RELAY_FEE_PPM,
                    true,
                    OpeningFault::None,
                )?;
                self.runtime.sync_gossip()?;
                let op1 = self
                    .runtime
                    .channel(a, &e1.channel)
                    .and_then(|st| st.get_funding_transaction_outpoint())
                    .context("midhop fallback missing op1")?;
                let op2 = self
                    .runtime
                    .channel(b, &e2.channel)
                    .and_then(|st| st.get_funding_transaction_outpoint())
                    .context("midhop fallback missing op2")?;
                let orig_fee_rate = self
                    .runtime
                    .channel(b, &e2.channel)
                    .map_or(super::RELAY_FEE_PPM, |st| {
                        st.local_tlc_info.tlc_fee_proportional_millionths
                    });
                let build_reply = self.runtime.request(a, |reply| {
                    FiberActorCommand::BuildPaymentRouter(
                        fnn::fiber::network::BuildRouterCommand {
                            amount: Some(AMOUNT),
                            udt_type_script: None,
                            hops_info: vec![
                                fnn::fiber::network::HopRequire {
                                    pubkey: self.runtime.peers[b],
                                    channel_outpoint: Some(op1.clone()),
                                },
                                fnn::fiber::network::HopRequire {
                                    pubkey: self.runtime.peers[d],
                                    channel_outpoint: Some(op2.clone()),
                                },
                            ],
                            final_tlc_expiry_delta: None,
                        },
                        reply,
                    )
                })?;
                let res = self.reply("midhop fallback BuildPaymentRouter", build_reply)?;
                ensure!(
                    res.router_hops.len() == 2,
                    "midhop fallback expected 2 router hops, got {}",
                    res.router_hops.len()
                );
                (a, b, d, e1.channel, e2.channel, op1, op2, orig_fee_rate, res.router_hops)
            };
        let relay_pk = self.runtime.peers[relay];
        let payee_pk = self.runtime.peers[payee];
        let is_node1 = relay_pk < payee_pk;
        let built_fee = stale_hops[0]
            .amount_received
            .saturating_sub(stale_hops[1].amount_received);
        let implied_fee_rate = built_fee.saturating_mul(1_000_000).div_ceil(AMOUNT);
        let raised_fee_rate = implied_fee_rate
            .max(orig_fee_rate)
            .max(10_000)
            .saturating_mul(5);

        // Block all outbound gossip from `relay` so `payer` CANNOT learn the updated fee via gossip.
        let linked_peers: Vec<usize> = self
            .runtime
            .links
            .keys()
            .filter_map(|&(from, to)| (from == relay).then_some(to))
            .collect();
        let mut gossip_blocks = Vec::new();
        for peer in linked_peers {
            if let Ok(inj) = (Fault::GossipLink {
                from: relay,
                to: peer,
                fault: crate::host::GossipLinkFault::Blackhole,
            })
            .inject(&mut self.runtime)
            {
                gossip_blocks.push(inj);
            }
        }

        // Advance virtual clock so the new ChannelUpdate carries a strictly newer timestamp.
        self.advance_clock_by(5_000);
        let update_res = (|| -> Result<()> {
            let mut upd_rx = self.runtime.request(relay, |reply| {
                FiberActorCommand::ControlFiberChannel(
                    fnn::fiber::channel::ChannelCommandWithId {
                        channel_id: ch2,
                        command: fnn::fiber::channel::ChannelCommand::Update(
                            fnn::fiber::channel::UpdateCommand {
                                enabled: Some(true),
                                tlc_expiry_delta: None,
                                tlc_minimum_value: None,
                                tlc_fee_proportional_millionths: Some(raised_fee_rate),
                            },
                            reply,
                        ),
                    },
                )
            })?;
            self.until("midhop probe relay updates outgoing fee rate", |_| {
                crate::scenario::receive(&mut upd_rx)?
                    .transpose()
                    .map_err(|e| anyhow::anyhow!("midhop UpdateChannel: {e}"))
            })?;
            for _ in 0..8 {
                self.step()?;
            }

            // Confirm `payer` still has the stale fee rate before sending the payment.
            let stale_seen = self
                .runtime
                .store(payer)?
                .get_latest_channel_update(&op2, is_node1)
                .map(|cu| cu.tlc_fee_proportional_millionths);
            ensure!(
                stale_seen != Some(raised_fee_rate),
                "midhop probe: payer unexpectedly already had raised fee rate before payment (gossip block failed)"
            );

            let preimage = Hash256::from(rng.random::<[u8; 32]>());
            let payment_hash: Hash256 =
                fnn::fiber_types::HashAlgorithm::CkbHash.hash(preimage).into();
            let invoice = self.create_public_hold_invoice(payee, AMOUNT, payment_hash)?;
            let sent_reply = self.runtime.request(payer, |reply| {
                FiberActorCommand::SendPaymentWithRouter(
                    fnn::fiber::payment::SendPaymentWithRouterCommand {
                        router: stale_hops,
                        invoice: Some(invoice),
                        ..Default::default()
                    },
                    reply,
                )
            })?;
            let sent = self.reply("midhop probe SendPaymentWithRouter", sent_reply)?;
            ensure!(sent.payment_hash == payment_hash);

            self.until("midhop probe stale-fee payment fails with FeeInsufficient", |s| {
                Ok((s.runtime.payment_status(payer, payment_hash)
                    == Some(fnn::fiber::PaymentStatus::Failed))
                .then_some(()))
            })?;

            // While gossip from `relay` is STILL blocked, `payer`'s gossip store MUST now contain
            // the raised fee rate learned directly from `RemoveTlcFail`'s embedded ChannelUpdate.
            self.until(
                "midhop probe payer learns raised fee from RemoveTlcFail embedded ChannelUpdate",
                |s| {
                    let fee = s
                        .runtime
                        .store(payer)?
                        .get_latest_channel_update(&op2, is_node1)
                        .map(|cu| cu.tlc_fee_proportional_millionths);
                    Ok((fee == Some(raised_fee_rate)).then_some(()))
                },
            )?;
            self.coverage
                .hit("swarm_midhop_dynamic_channel_update_reroute");
            Ok(())
        })();

        // Always heal gossip blocks and restore original fee rate before propagating any error.
        for inj in gossip_blocks {
            inj.heal(&mut self.runtime);
        }
        self.advance_clock_by(5_000);
        if let Ok(mut restore_rx) = self.runtime.request(relay, |reply| {
            FiberActorCommand::ControlFiberChannel(fnn::fiber::channel::ChannelCommandWithId {
                channel_id: ch2,
                command: fnn::fiber::channel::ChannelCommand::Update(
                    fnn::fiber::channel::UpdateCommand {
                        enabled: Some(true),
                        tlc_expiry_delta: None,
                        tlc_minimum_value: None,
                        tlc_fee_proportional_millionths: Some(orig_fee_rate),
                    },
                    reply,
                ),
            })
        }) {
            let _ = self.until("midhop probe restore original fee rate", |_| {
                crate::scenario::receive(&mut restore_rx)?
                    .transpose()
                    .map_err(|e| anyhow::anyhow!("restore UpdateChannel: {e}"))
            });
        }
        self.runtime.sync_gossip()?;
        update_res
    }

    /// Bug #20 regression probe: verify that an invoice-less non-keysend final-hop `AddTlc`
    /// targeting a node holding a preimage in its global store (e.g. relay/CCH/keysend) is
    /// rejected and NEVER leaks the preimage.
    pub(super) fn run_random_bug20_preimage_oracle_probe(
        &mut self,
        seed: u64,
        edges: &[Edge],
    ) -> Result<()> {
        use fnn::fiber::graph::NetworkGraphStateStore as _;
        use fnn::invoice::PreimageStore as _;

        let mut rng = domain_rng(seed, b"bug20pre");
        let mut candidates: Vec<(usize, usize, ckb_types::packed::OutPoint)> = edges
            .iter()
            .filter_map(|e| {
                let (a, b) = if rng.random() {
                    (e.sender, e.receiver)
                } else {
                    (e.receiver, e.sender)
                };
                if !self.runtime.node_available(a)
                    || !self.runtime.node_available(b)
                    || !self.runtime.channel_online(a, b, &e.channel)
                {
                    return None;
                }
                let st = self.runtime.channel(a, &e.channel)?;
                let op = st.get_funding_transaction_outpoint()?;
                (st.local_tlc_info.enabled && st.get_local_balance() >= 50_000)
                    .then_some((a, b, op))
            })
            .collect();
        candidates.shuffle(&mut rng);
        let (attacker, victim, funding_outpoint) = if let Some(pick) = candidates.into_iter().next()
        {
            pick
        } else {
            let (u, v) = self
                .runtime
                .links
                .keys()
                .copied()
                .find(|&(a, b)| {
                    a < b
                        && self.runtime.node_available(a)
                        && self.runtime.node_available(b)
                        && self.runtime.link(a, b)
                })
                .context("bug20 fallback: no connected peer link available")?;
            let e = self.open_between(
                u,
                v,
                FUNDING_AMOUNT,
                super::RELAY_FEE_PPM,
                true,
                OpeningFault::None,
            )?;
            let op = self
                .runtime
                .channel(u, &e.channel)
                .and_then(|st| st.get_funding_transaction_outpoint())
                .context("bug20 fallback missing funding outpoint")?;
            (u, v, op)
        };
        let secret_preimage = Hash256::from(rng.random::<[u8; 32]>());
        let secret_hash: Hash256 = HashAlgorithm::CkbHash.hash(secret_preimage).into();
        let victim_store = self.runtime.store(victim)?;
        // Seed preimage on victim WITHOUT creating an invoice (models a relay/CCH/keysend node).
        victim_store.insert_preimage(secret_hash, secret_preimage);

        let reply = self.runtime.request(attacker, |reply| {
            FiberActorCommand::SendPayment(
                SendPaymentCommand {
                    target_pubkey: Some(self.runtime.peers[victim]),
                    amount: Some(10_000),
                    payment_hash: Some(secret_hash),
                    keysend: Some(false),
                    allow_self_payment: false,
                    ..Default::default()
                },
                reply,
            )
        })?;
        let submit_res = self.reply("bug20 probe SendPayment", reply);
        if submit_res.is_err() {
            // Fall back to explicit `SendPaymentWithRouter` over the direct live channel so
            // post-wave `PaymentHistory` penalties or mutated min-tlc cannot silently skip Bug #20.
            let router_reply = self.runtime.request(attacker, |reply| {
                FiberActorCommand::SendPaymentWithRouter(
                    fnn::fiber::payment::SendPaymentWithRouterCommand {
                        payment_hash: Some(secret_hash),
                        router: vec![fnn::fiber_types::RouterHop {
                            target: self.runtime.peers[victim],
                            channel_outpoint: funding_outpoint,
                            amount_received: 10_000,
                            incoming_tlc_expiry:
                                fnn::fiber::config::DEFAULT_FINAL_TLC_EXPIRY_DELTA,
                        }],
                        invoice: None,
                        custom_records: None,
                        keysend: Some(false),
                        udt_type_script: None,
                        dry_run: false,
                    },
                    reply,
                )
            })?;
            self.reply("bug20 fallback SendPaymentWithRouter", router_reply)?;
        }
        self.until("bug20 invoice-less non-keysend payment resolves", |s| {
            let st = s.runtime.payment_status(attacker, secret_hash);
            Ok(st.filter(|st| matches!(st, PaymentStatus::Success | PaymentStatus::Failed)))
        })?;
        let status = self.runtime.payment_status(attacker, secret_hash);
        let leaked_preimage = self
            .runtime
            .store(attacker)?
            .get_payment_session(secret_hash)
            .and_then(|s| s.payment_preimage());
        victim_store.remove_preimage(&secret_hash);
        ensure!(
            status == Some(PaymentStatus::Failed) && leaked_preimage.is_none(),
            "Bug #20 VIOLATION: attacker {} extracted secret preimage from invoice-less node {} (status={status:?}, leaked={})",
            NAMES[attacker],
            NAMES[victim],
            leaked_preimage.is_some()
        );
        self.coverage
            .hit("swarm_bug20_invoiceless_preimage_oracle_blocked");
        Ok(())
    }

    /// Targeted regression probes for Bugs #28 (MPP partial-settle premature `Paid` -> shard 2
    /// refund/loss on restart) and #29 (incomplete non-hold MPP shard wedged forever across
    /// restart because `retry_hold_tlc_sets` skipped timeout when `get_preimage().is_some()`).
    pub(super) fn run_random_bug28_and_bug29_mpp_probes(
        &mut self,
        seed: u64,
        core: [usize; 4],
    ) -> Result<()> {
        let [u, v, _, _] = core;
        self.until("Bug #28/#29 MPP direct link connected", |s| {
            Ok((s.runtime.node_available(u)
                && s.runtime.node_available(v)
                && s.runtime.link(u, v))
            .then_some(()))
        })?;
        let mut rng = StdRng::seed_from_u64(seed ^ 0x6275_6732_3832_3900);
        let cap = FUNDING_AMOUNT * 5;

        let direct_cap_excluding = |driver: &Driver, from: usize, to: usize, exclude: Hash256| -> u128 {
            driver
                .runtime
                .store(from)
                .ok()
                .map(|st| {
                    st.get_all_channel_states()
                        .into_iter()
                        .filter(|c| {
                            c.is_ready()
                                && c.remote_pubkey == driver.runtime.peers[to]
                                && c.get_id() != exclude
                        })
                        .map(|c| c.get_local_balance())
                        .sum::<u128>()
                })
                .unwrap_or(0)
        };

        // --- Bug #28 probe: partial MPP settle + payee crash/restart before shard 2 settles ---
        let _ch28_a = self.public_edge(u, v, cap, 0)?.channel;
        let ch28_b = self.public_edge(u, v, cap, 0)?.channel;
        self.step()?;
        let non_b28 = direct_cap_excluding(self, u, v, ch28_b);
        let amount28 = non_b28 + FUNDING_AMOUNT * 2;
        let v_key = Privkey::from([(v + 1) as u8; 32]);
        let pre28 = Hash256::from(rng.random::<[u8; 32]>());
        let hash28: Hash256 = HashAlgorithm::CkbHash.hash(pre28).into();
        let secret28 = Hash256::from(rng.random::<[u8; 32]>());
        let inv28 = InvoiceBuilder::new(Currency::Fibd)
            .amount(Some(amount28))
            .payment_hash(hash28)
            .payee_pub_key(self.runtime.peers[v].into())
            .allow_mpp(true)
            .payment_secret(secret28)
            .build_with_sign(|msg| SECP256K1.sign_ecdsa_recoverable(msg, &v_key.0))?;
        let inv28_str = inv28.to_string();
        let mut add28 = self
            .runtime
            .request(v, |reply| FiberActorCommand::AddInvoice(inv28, None, reply))?;
        self.until("Bug #28 MPP hold invoice added", |_| {
            crate::scenario::receive(&mut add28)?
                .transpose()
                .map_err(Into::into)
        })?;
        let sent28 = self.pay(
            u,
            SendPaymentCommand {
                invoice: Some(inv28_str),
                max_parts: Some(8),
                max_fee_amount: Some(0),
                ..Default::default()
            },
        )?;
        ensure!(sent28 == hash28);
        let (ch28_first, ch28_stall) =
            self.until("Bug #28 >=2 MPP shards received on distinct channels", |s| {
                let Ok(store) = s.runtime.store(v) else {
                    return Ok(None);
                };
                if store.get_invoice_status(&hash28) != Some(CkbInvoiceStatus::Received) {
                    return Ok(None);
                }
                let mut distinct_channels: Vec<Hash256> = store
                    .get_payment_hold_tlcs(hash28)
                    .into_iter()
                    .map(|h| h.channel_id)
                    .collect();
                distinct_channels.sort();
                distinct_channels.dedup();
                if distinct_channels.len() < 2 {
                    return Ok(None);
                }
                Ok(Some((distinct_channels[0], distinct_channels[1])))
            })?;
        // Stall only `ch28_stall` from v -> u so `ch28_first` settles completely while `ch28_stall`
        // remains unsettled, then crash & restart `v`.
        let stall_peer = self
            .runtime
            .channel(v, &ch28_stall)
            .and_then(|st| {
                self.runtime
                    .peers
                    .iter()
                    .position(|pk| *pk == st.remote_pubkey)
            })
            .unwrap_or(u);
        let stall_second = Fault::BlackholePeer {
            from: v,
            to: stall_peer,
            matcher: crate::host::FrameMatcher::channel(
                crate::host::FrameKindFilter::Any,
                ch28_stall,
            ),
        }
        .inject(&mut self.runtime)?;
        let mut settle28 = self.runtime.request(v, |reply| {
            FiberActorCommand::SettleInvoice(hash28, pre28, reply)
        })?;
        self.until("Bug #28 SettleInvoice accepted", |_| {
            crate::scenario::receive(&mut settle28)?
                .transpose()
                .map_err(Into::into)
        })?;
        self.until(
            "Bug #28 first shard settled while stalled shard still pending",
            |s| {
                let first_clear = s.runtime.channel(v, &ch28_first).is_some_and(|ch| {
                    !ch.tlc_state
                        .received_tlcs
                        .tlcs
                        .iter()
                        .any(|t| t.payment_hash == hash28)
                });
                let second_pending = s.runtime.channel(v, &ch28_stall).is_some_and(|ch| {
                    ch.tlc_state
                        .received_tlcs
                        .tlcs
                        .iter()
                        .any(|t| t.payment_hash == hash28)
                });
                Ok((first_clear && second_pending).then_some(()))
            },
        )?;
        // With Bug #28 unfixed, settling shard 1 flips invoice to `Paid` immediately, causing
        // restart recovery (`CheckChannels` / `retry_hold_tlc_sets`) to reject/refund shard 2.
        let payee_crash = Fault::Crash(v).inject(&mut self.runtime)?;
        for _ in 0..4 {
            self.step()?;
        }
        stall_second.heal(&mut self.runtime);
        payee_crash.heal(&mut self.runtime);
        self.until("Bug #28 payee online after partial-MPP restart", |s| {
            Ok((s.runtime.node_available(v) && s.runtime.link(v, u)).then_some(()))
        })?;
        self.until("Bug #28 MPP payment completes with all shards paid", |s| {
            let payer_status = s.runtime.payment_status(u, hash28);
            if payer_status == Some(PaymentStatus::Failed) {
                anyhow::bail!(
                    "Bug #28 VIOLATION: MPP payment {hash28} failed/refunded shard 2 after partial-settle restart"
                );
            }
            let Ok(store) = s.runtime.store(v) else {
                return Ok(None);
            };
            let payee_paid = store.get_invoice_status(&hash28) == Some(CkbInvoiceStatus::Paid);
            let stall_clear = s.runtime.channel(v, &ch28_stall).is_some_and(|ch| {
                !ch.tlc_state
                    .received_tlcs
                    .tlcs
                    .iter()
                    .any(|t| t.payment_hash == hash28)
            });
            Ok(
                (payer_status == Some(PaymentStatus::Success) && payee_paid && stall_clear)
                    .then_some(()),
            )
        })?;
        self.coverage.hit("swarm_bug28_mpp_partial_settle_safe");

        // --- Bug #29 probe: incomplete non-hold MPP shard (preimage stored) across restart ---
        // Use the reverse direct link `v -> u` with two fresh channels (`ch29_a`, `ch29_b`).
        let _ch29_a = self.public_edge(v, u, cap, 0)?.channel;
        let ch29_b_edge = self.public_edge(v, u, cap, 0)?;
        let ch29_b = ch29_b_edge.channel;
        let ch29_b_funding = ch29_b_edge.funding_tx;
        self.step()?;
        let non_b29 = direct_cap_excluding(self, v, u, ch29_b);
        let amount29 = non_b29 + FUNDING_AMOUNT * 2;
        let u_key = Privkey::from([(u + 1) as u8; 32]);
        let pre29 = Hash256::from(rng.random::<[u8; 32]>());
        let hash29: Hash256 = HashAlgorithm::CkbHash.hash(pre29).into();
        let secret29 = Hash256::from(rng.random::<[u8; 32]>());
        let inv29 = InvoiceBuilder::new(Currency::Fibd)
            .amount(Some(amount29))
            .payment_hash(hash29)
            .payee_pub_key(self.runtime.peers[u].into())
            .allow_mpp(true)
            .payment_secret(secret29)
            .build_with_sign(|msg| SECP256K1.sign_ecdsa_recoverable(msg, &u_key.0))?;
        let inv29_str = inv29.to_string();
        let mut add29 = self.runtime.request(u, |reply| {
            FiberActorCommand::AddInvoice(inv29, Some(pre29), reply)
        })?;
        self.until("Bug #29 non-hold MPP invoice added", |_| {
            crate::scenario::receive(&mut add29)?
                .transpose()
                .map_err(Into::into)
        })?;
        // Block `ch29_b` from `v -> u`: because `amount29 > non_b29`, the remaining direct
        // channels deliver partial shard(s) to `u` that CANNOT complete `amount29` without `ch29_b`,
        // leaving `u` holding an incomplete shard on an `Open` non-hold invoice (preimage persisted).
        let block_shard2 = Fault::BlackholePeer {
            from: v,
            to: u,
            matcher: crate::host::FrameMatcher::channel(
                crate::host::FrameKindFilter::Any,
                ch29_b,
            ),
        }
        .inject(&mut self.runtime)?;
        let sent29 = self.pay(
            v,
            SendPaymentCommand {
                invoice: Some(inv29_str),
                max_parts: Some(8),
                max_fee_amount: Some(0),
                ..Default::default()
            },
        )?;
        ensure!(sent29 == hash29);
        self.until("Bug #29 shard 1 held on payee with Open invoice", |s| {
            let Ok(store) = s.runtime.store(u) else {
                return Ok(None);
            };
            let is_open = store.get_invoice_status(&hash29) == Some(CkbInvoiceStatus::Open);
            let holds = store.get_payment_hold_tlcs(hash29);
            Ok((is_open && !holds.is_empty()).then_some(()))
        })?;
        // Crash `u` while holding incomplete non-hold shard 1, stay offline past
        // its persisted `hold_expire_at` (`DEFAULT_HOLD_TLC_TIMEOUT`, 120s in non-test builds),
        // then restart `u`. On restart `retry_hold_tlc_sets` runs with `now >= hold_expire_at`
        // and must immediately time out and remove shard 1 instead of skipping timeout because
        // `get_preimage().is_some()` (Bug #29).
        let pre_crash_holds: Vec<(Hash256, u64, u64)> = self
            .runtime
            .store(u)?
            .get_payment_hold_tlcs(hash29)
            .into_iter()
            .map(|h| (h.channel_id, h.tlc_id, h.hold_expire_at))
            .collect();
        let max_hold_expire_at = pre_crash_holds
            .iter()
            .map(|&(_, _, exp)| exp)
            .max()
            .unwrap_or_else(|| self.clock_ms() + 125_000);
        let payee_crash2 = Fault::Crash(u).inject(&mut self.runtime)?;
        for _ in 0..4 {
            self.step()?;
        }
        self.advance_clock_past(max_hold_expire_at.saturating_add(1_000));
        payee_crash2.heal(&mut self.runtime);
        self.until("Bug #29 payee online after restart", |s| {
            Ok((s.runtime.node_available(u) && s.runtime.link(u, v)).then_some(()))
        })?;
        // Verify every pre-crash persisted incomplete non-hold MPP shard timed out immediately on
        // restart instead of being skipped because `get_preimage().is_some()` (Bug #29). Note:
        // under high WAN latency, `v`'s live `PaymentActor` may retry new shards after `u`
        // restarts with fresh `+120s` deadlines, so check specifically the pre-crash `(channel, tlc)`
        // set and then heal `block_shard2` so any retried attempt completes cleanly.
        if let Err(err) = self.until(
            "Bug #29 incomplete non-hold MPP shard timed out after restart",
            |s| {
                let Ok(store) = s.runtime.store(u) else {
                    return Ok(None);
                };
                let current_holds = store.get_payment_hold_tlcs(hash29);
                let pre_crash_holds_cleared = pre_crash_holds.iter().all(|&(ch_id, tlc_id, _)| {
                    !current_holds
                        .iter()
                        .any(|h| h.channel_id == ch_id && h.tlc_id == tlc_id)
                });
                let all_pre_crash_failed = pre_crash_holds.iter().all(|&(ch_id, tlc_id, _)| {
                    store.get_channel_actor_state(&ch_id).is_some_and(|ch| {
                        ch.tlc_state.received_tlcs.tlcs.iter().any(|t| {
                            t.id() == tlc_id
                                && t.payment_hash == hash29
                                && matches!(
                                    (&t.status, &t.removed_reason),
                                    (
                                        fnn::fiber_types::TlcStatus::Inbound(
                                            fnn::fiber_types::InboundTlcStatus::RemoveAckConfirmed
                                        ),
                                        Some(fnn::fiber_types::RemoveTlcReason::RemoveTlcFail(_))
                                    )
                                )
                        })
                    })
                });
                Ok((pre_crash_holds_cleared && all_pre_crash_failed).then_some(()))
            },
        ) {
            let store = self.runtime.store(u)?;
            let holds = store.get_payment_hold_tlcs(hash29);
            let inv_status = store.get_invoice_status(&hash29);
            let rem: Vec<_> = store
                .get_all_channel_states()
                .into_iter()
                .filter(|ch| ch.remote_pubkey == self.runtime.peers[v])
                .flat_map(|ch| {
                    let cid = ch.id;
                    let cstate = ch.state;
                    ch.tlc_state
                        .received_tlcs
                        .tlcs
                        .clone()
                        .into_iter()
                        .filter(move |t| t.payment_hash == hash29)
                        .map(move |t| (cid, cstate, t.tlc_id, t.status, t.removed_reason))
                })
                .collect();
            anyhow::bail!(
                "{err} (inv_status={inv_status:?}, holds={holds:?}, remaining_received_tlcs={rem:?})"
            );
        }
        // Now cancel the invoice, heal the blackhole on `ch29_b`, and reconnect `(v, u)` so the
        // blackholed `ch29_b` shard replays, is rejected cleanly, and `v`'s payment reaches final.
        let mut cancel29 = self
            .runtime
            .request(u, |reply| FiberActorCommand::CancelInvoice(hash29, reply))?;
        self.until("Bug #29 cancel invoice", |_| {
            crate::scenario::receive(&mut cancel29)?
                .transpose()
                .map_err(|e| anyhow::anyhow!("Bug #29 cancel invoice: {e:?}"))
        })?;
        block_shard2.heal(&mut self.runtime);
        let _ = Fault::Disconnect(v, u).inject(&mut self.runtime)?;
        // If `v` legitimately force-closed `ch29_b` during the `+122s` virtual clock jump while
        // `block_shard2` blackholed `CommitmentSignedV2`/`ReestablishChannelV2`, finish its
        // on-chain settlement so attempt 6 observes the on-chain TLC removal and drains cleanly.
        if let Some(commitment) = self.runtime.chain.funding_spend(ch29_b_funding) {
            self.start_watchtowers([v, u])?;
            self.scan_onchain([v, u])?;
            self.finish_onchain_close([v, u], ch29_b, commitment)?;
        }
        // Under high WAN latency (`wan=20..250ms`), any post-restart retried shard may arrive
        // with a fresh `+120s` hold deadline or require extra ticks for `ReestablishChannelV2` +
        // `RemoveTlc` + `RevokeAndAckV2` round trips; advance past any residual hold deadline once
        // the initial drain pass hasn't finished yet.
        let mut drained = false;
        let mut settled_force_close = false;
        for pass in 0..2 {
            for _ in 0..super::PHASE_TICKS {
                if !settled_force_close {
                    if let Some(commitment) = self.runtime.chain.funding_spend(ch29_b_funding) {
                        self.start_watchtowers([v, u])?;
                        self.scan_onchain([v, u])?;
                        self.finish_onchain_close([v, u], ch29_b, commitment)?;
                        settled_force_close = true;
                    }
                }
                if self
                    .runtime
                    .payment_status(v, hash29)
                    .is_some_and(|st| st.is_final())
                {
                    drained = true;
                    break;
                }
                self.step()?;
            }
            if drained {
                break;
            }
            if pass == 0 {
                if let Ok(store) = self.runtime.store(u) {
                    if let Some(max_exp) = store
                        .get_payment_hold_tlcs(hash29)
                        .into_iter()
                        .map(|h| h.hold_expire_at)
                        .max()
                    {
                        self.advance_clock_past(max_exp.saturating_add(1_000));
                    }
                }
            }
        }
        if !drained {
            let v_status = self.runtime.payment_status(v, hash29);
            let v_session = self.runtime.store(v).ok().and_then(|s| {
                use fnn::fiber::graph::NetworkGraphStateStore as _;
                s.get_payment_session(hash29)
            });
            let attempts_summary: Vec<_> = v_session
                .as_ref()
                .map(|sess| {
                    sess.attempts()
                        .map(|a| {
                            (
                                a.id,
                                a.status,
                                a.route.nodes.first().map(|h| h.channel_outpoint.clone()),
                                a.last_error.clone(),
                            )
                        })
                        .collect()
                })
                .unwrap_or_default();
            let u_inv = self
                .runtime
                .store(u)
                .ok()
                .and_then(|s| s.get_invoice_status(&hash29));
            let u_holds = self
                .runtime
                .store(u)
                .ok()
                .map(|s| s.get_payment_hold_tlcs(hash29))
                .unwrap_or_default();
            let ch_b_v = self.runtime.channel(v, &ch29_b).map(|st| {
                (
                    st.state,
                    st.connectivity_state,
                    st.reestablishing,
                    st.tlc_state.waiting_ack,
                    st.tlc_state.offered_tlcs.tlcs.len(),
                    st.tlc_state.received_tlcs.tlcs.len(),
                )
            });
            let ch_b_u = self.runtime.channel(u, &ch29_b).map(|st| {
                (
                    st.state,
                    st.connectivity_state,
                    st.reestablishing,
                    st.tlc_state.waiting_ack,
                    st.tlc_state.offered_tlcs.tlcs.len(),
                    st.tlc_state.received_tlcs.tlcs.len(),
                )
            });
            anyhow::bail!(
                "timed out waiting for Bug #29 payment drained cleanly (v={} u={} v_status={v_status:?} u_inv={u_inv:?} u_holds={} ch29_b_v={ch_b_v:?} ch29_b_u={ch_b_u:?} attempts={attempts_summary:?})",
                NAMES[v],
                NAMES[u],
                u_holds.len(),
            );
        }
        self.coverage.hit("swarm_bug29_nonhold_mpp_restart_timeout");
        Ok(())
    }

    /// Compact live Swarm regression probes for Bugs #40 (`build_router` linear expiry sum +
    /// `enabled`/`tlc_minimum_value` enforcement), #44 (`is_risk_of_penalty()` during
    /// `AwaitingChannelReady`), and #50 (self-payment `max_fee_amount` enforcement).
    pub(super) fn run_random_bugs40_44_50_probes(
        &mut self,
        core: [usize; 4],
    ) -> Result<()> {
        use crate::host::{FrameKindFilter, FrameMatcher};
        use fnn::fiber::channel::{ChannelCommand, ChannelCommandWithId};
        use fnn::fiber::graph::NetworkGraphStateStore as _;
        use fnn::fiber::network::OpenChannelCommand;

        let [a, b, c, d] = core;
        // --- Bug #40: 3-hop BuildPaymentRouter linear expiry + tlc_minimum_value + disabled ---
        let e_ab = self.open_between(
            a,
            b,
            FUNDING_AMOUNT,
            super::RELAY_FEE_PPM,
            true,
            OpeningFault::None,
        )?;
        let e_bd = self.open_between(
            b,
            d,
            FUNDING_AMOUNT,
            super::RELAY_FEE_PPM,
            true,
            OpeningFault::None,
        )?;
        let e_dc = self.open_between(
            d,
            c,
            FUNDING_AMOUNT,
            super::RELAY_FEE_PPM,
            true,
            OpeningFault::None,
        )?;
        self.runtime.sync_gossip()?;
        let op_ab = self
            .runtime
            .channel(a, &e_ab.channel)
            .and_then(|st| st.get_funding_transaction_outpoint())
            .context("bug40 missing op_ab")?;
        let op_bd = self
            .runtime
            .channel(b, &e_bd.channel)
            .and_then(|st| st.get_funding_transaction_outpoint())
            .context("bug40 missing op_bd")?;
        let op_dc = self
            .runtime
            .channel(d, &e_dc.channel)
            .and_then(|st| st.get_funding_transaction_outpoint())
            .context("bug40 missing op_dc")?;
        let delta_bd = self
            .runtime
            .channel(b, &e_bd.channel)
            .context("bug40 missing b-d state")?
            .local_tlc_info
            .tlc_expiry_delta;
        let delta_dc = self
            .runtime
            .channel(d, &e_dc.channel)
            .context("bug40 missing d-c state")?
            .local_tlc_info
            .tlc_expiry_delta;
        let final_delta = fnn::fiber::config::DEFAULT_FINAL_TLC_EXPIRY_DELTA;
        let hops_info = vec![
            fnn::fiber::network::HopRequire {
                pubkey: self.runtime.peers[b],
                channel_outpoint: Some(op_ab),
            },
            fnn::fiber::network::HopRequire {
                pubkey: self.runtime.peers[d],
                channel_outpoint: Some(op_bd),
            },
            fnn::fiber::network::HopRequire {
                pubkey: self.runtime.peers[c],
                channel_outpoint: Some(op_dc),
            },
        ];
        let build_ok_rx = self.runtime.request(a, |reply| {
            FiberActorCommand::BuildPaymentRouter(
                fnn::fiber::network::BuildRouterCommand {
                    amount: Some(50_000),
                    udt_type_script: None,
                    hops_info: hops_info.clone(),
                    final_tlc_expiry_delta: Some(final_delta),
                },
                reply,
            )
        })?;
        let built = self.reply("bug40 BuildPaymentRouter 3-hop", build_ok_rx)?;
        let expected_first_expiry = final_delta + delta_dc + delta_bd;
        ensure!(
            built.router_hops.len() == 3
                && built.router_hops[0].incoming_tlc_expiry == expected_first_expiry,
            "Bug #40 VIOLATION: 3-hop BuildPaymentRouter expiry {} != linear sum {expected_first_expiry}",
            built.router_hops.first().map_or(0, |h| h.incoming_tlc_expiry)
        );
        // Set tlc_minimum_value > 50_000 on b->d; BuildPaymentRouter(50_000) must reject.
        self.advance_clock_by(2_000);
        let upd_min = self.runtime.request(b, |reply| {
            FiberActorCommand::ControlFiberChannel(ChannelCommandWithId {
                channel_id: e_bd.channel,
                command: ChannelCommand::Update(
                    fnn::fiber::channel::UpdateCommand {
                        enabled: Some(true),
                        tlc_expiry_delta: None,
                        tlc_minimum_value: Some(100_000),
                        tlc_fee_proportional_millionths: None,
                    },
                    reply,
                ),
            })
        })?;
        self.reply("bug40 update min_value", upd_min)?;
        self.runtime.sync_gossip()?;
        let build_min_rx = self.runtime.request(a, |reply| {
            FiberActorCommand::BuildPaymentRouter(
                fnn::fiber::network::BuildRouterCommand {
                    amount: Some(50_000),
                    udt_type_script: None,
                    hops_info: hops_info.clone(),
                    final_tlc_expiry_delta: Some(final_delta),
                },
                reply,
            )
        })?;
        let min_res = self.reply("bug40 BuildPaymentRouter below min", build_min_rx);
        ensure!(
            min_res.is_err(),
            "Bug #40 VIOLATION: BuildPaymentRouter accepted amount < tlc_minimum_value"
        );
        // Disable b->d; BuildPaymentRouter must reject.
        self.advance_clock_by(2_000);
        let upd_dis = self.runtime.request(b, |reply| {
            FiberActorCommand::ControlFiberChannel(ChannelCommandWithId {
                channel_id: e_bd.channel,
                command: ChannelCommand::Update(
                    fnn::fiber::channel::UpdateCommand {
                        enabled: Some(false),
                        tlc_expiry_delta: None,
                        tlc_minimum_value: Some(0),
                        tlc_fee_proportional_millionths: None,
                    },
                    reply,
                ),
            })
        })?;
        self.reply("bug40 disable b->d", upd_dis)?;
        self.runtime.sync_gossip()?;
        let build_dis_rx = self.runtime.request(a, |reply| {
            FiberActorCommand::BuildPaymentRouter(
                fnn::fiber::network::BuildRouterCommand {
                    amount: Some(50_000),
                    udt_type_script: None,
                    hops_info,
                    final_tlc_expiry_delta: Some(final_delta),
                },
                reply,
            )
        })?;
        let dis_res = self.reply("bug40 BuildPaymentRouter disabled", build_dis_rx);
        // Always restore b->d policy before checking result so no disabled channel lingers.
        self.advance_clock_by(2_000);
        let upd_restore = self.runtime.request(b, |reply| {
            FiberActorCommand::ControlFiberChannel(ChannelCommandWithId {
                channel_id: e_bd.channel,
                command: ChannelCommand::Update(
                    fnn::fiber::channel::UpdateCommand {
                        enabled: Some(true),
                        tlc_expiry_delta: None,
                        tlc_minimum_value: Some(0),
                        tlc_fee_proportional_millionths: None,
                    },
                    reply,
                ),
            })
        })?;
        self.reply("bug40 restore b->d", upd_restore)?;
        self.runtime.sync_gossip()?;
        ensure!(
            dis_res.is_err(),
            "Bug #40 VIOLATION: BuildPaymentRouter accepted disabled channel b->d"
        );
        self.coverage.hit("swarm_bug40_build_router_expiry_and_policy");

        // --- Bug #50: Self-payment must reject routes exceeding max_fee_amount ---
        // Core diamond has cycle a -> b -> d -> c -> a. Pick a core node `self_node` with no
        // live private inbound channels (whose fee cannot be updated via `UpdateChannel`), then
        // ensure every public inbound channel pointing into `self_node` charges at least
        // `RELAY_FEE_PPM` (1000 ppm -> >= 500 shannons on 500_000) so no 0-fee back-edge exists.
        let _e_ca = self.open_between(
            c,
            a,
            FUNDING_AMOUNT,
            super::RELAY_FEE_PPM,
            true,
            OpeningFault::None,
        )?;
        let has_private_inbound = |target: usize| -> bool {
            let target_pk = self.runtime.peers[target];
            (0..self.runtime.peers.len()).any(|peer| {
                peer != target
                    && self.runtime.node_available(peer)
                    && self.runtime.store(peer).ok().is_some_and(|store| {
                        store
                            .get_channel_states(Some(target_pk))
                            .into_iter()
                            .filter(|(_, _, st)| *st == fnn::fiber::ChannelState::ChannelReady)
                            .any(|(_, ch_id, _)| {
                                self.runtime.channel(peer, &ch_id).is_some_and(|st| {
                                    !st.is_public()
                                        && st.local_tlc_info.enabled
                                        && st.local_tlc_info.tlc_fee_proportional_millionths
                                            < super::RELAY_FEE_PPM
                                })
                            })
                    })
            })
        };
        let self_node = [a, b, c, d]
            .into_iter()
            .find(|&n| !has_private_inbound(n))
            .unwrap_or(a);
        let self_has_zero_fee_private = has_private_inbound(self_node);
        let self_pk = self.runtime.peers[self_node];
        let mut saved_inbound_fees: Vec<(usize, Hash256, u128)> = Vec::new();
        for peer in 0..self.runtime.peers.len() {
            if peer == self_node || !self.runtime.node_available(peer) {
                continue;
            }
            let Ok(store) = self.runtime.store(peer) else {
                continue;
            };
            let peer_channels: Vec<(Hash256, u128)> = store
                .get_channel_states(Some(self_pk))
                .into_iter()
                .filter(|(_, _, st)| *st == fnn::fiber::ChannelState::ChannelReady)
                .filter_map(|(_, ch_id, _)| {
                    let st = self.runtime.channel(peer, &ch_id)?;
                    (st.is_public()
                        && st.local_tlc_info.enabled
                        && st.local_tlc_info.tlc_fee_proportional_millionths < super::RELAY_FEE_PPM)
                        .then_some((ch_id, st.local_tlc_info.tlc_fee_proportional_millionths))
                })
                .collect();
            if !peer_channels.is_empty() {
                self.advance_clock_by(2_000);
            }
            for (ch_id, orig_fee) in peer_channels {
                let rx = self.runtime.request(peer, |reply| {
                    FiberActorCommand::ControlFiberChannel(ChannelCommandWithId {
                        channel_id: ch_id,
                        command: ChannelCommand::Update(
                            fnn::fiber::channel::UpdateCommand {
                                enabled: None,
                                tlc_expiry_delta: None,
                                tlc_minimum_value: None,
                                tlc_fee_proportional_millionths: Some(super::RELAY_FEE_PPM),
                            },
                            reply,
                        ),
                    })
                })?;
                if self.reply("bug50 raise inbound fee", rx).is_ok() {
                    saved_inbound_fees.push((peer, ch_id, orig_fee));
                }
            }
        }
        self.runtime.sync_gossip()?;
        let self_pay_rx = self.runtime.request(self_node, |reply| {
            FiberActorCommand::SendPayment(
                SendPaymentCommand {
                    target_pubkey: Some(self_pk),
                    amount: Some(500_000),
                    keysend: Some(true),
                    allow_self_payment: true,
                    max_fee_amount: Some(1),
                    ..Default::default()
                },
                reply,
            )
        })?;
        let bug50_check = if let Ok(submitted) = self.reply("bug50 self-payment max_fee", self_pay_rx)
        {
            let status = self.until("bug50 self-payment resolves", |s| {
                let st = s.runtime.payment_status(self_node, submitted.payment_hash);
                Ok(st.filter(|st| st.is_final()))
            })?;
            let fee_paid = self
                .runtime
                .store(self_node)
                .ok()
                .and_then(|s| s.get_payment_session(submitted.payment_hash))
                .map_or(u128::MAX, |sess| sess.fee_paid());
            if status != PaymentStatus::Failed && (!self_has_zero_fee_private || fee_paid > 1) {
                Err(anyhow::anyhow!(
                    "Bug #50 VIOLATION: self-payment bypassed max_fee_amount=1 with status {status:?} fee_paid={fee_paid}"
                ))
            } else {
                Ok(())
            }
        } else {
            Ok(())
        };
        if !saved_inbound_fees.is_empty() {
            self.advance_clock_by(2_000);
            for (peer, ch_id, orig_fee) in saved_inbound_fees {
                if let Ok(rx) = self.runtime.request(peer, |reply| {
                    FiberActorCommand::ControlFiberChannel(ChannelCommandWithId {
                        channel_id: ch_id,
                        command: ChannelCommand::Update(
                            fnn::fiber::channel::UpdateCommand {
                                enabled: None,
                                tlc_expiry_delta: None,
                                tlc_minimum_value: None,
                                tlc_fee_proportional_millionths: Some(orig_fee),
                            },
                            reply,
                        ),
                    })
                }) {
                    let _ = self.reply("bug50 restore inbound fee", rx);
                }
            }
            self.runtime.sync_gossip()?;
        }
        bug50_check?;
        self.coverage.hit("swarm_bug50_self_payment_max_fee_enforced");

        // --- Bug #44: AwaitingChannelReady with signed commitment must report is_risk_of_penalty() ---
        let block_ready = (Fault::BlackholePeer {
            from: b,
            to: a,
            matcher: FrameMatcher::kind(FrameKindFilter::ChannelReadyV2),
        })
        .inject(&mut self.runtime)?;
        let open_rx = self.runtime.request(a, |reply| {
            FiberActorCommand::OpenChannel(
                OpenChannelCommand {
                    pubkey: self.runtime.peers[b],
                    funding_amount: FUNDING_AMOUNT,
                    public: true,
                    one_way: false,
                    shutdown_script: None,
                    funding_udt_type_script: None,
                    commitment_fee_rate: None,
                    commitment_delay_epoch: None,
                    funding_fee_rate: None,
                    tlc_expiry_delta: None,
                    tlc_min_value: None,
                    tlc_fee_proportional_millionths: Some(super::RELAY_FEE_PPM),
                    max_tlc_value_in_flight: None,
                    max_tlc_number_in_flight: None,
                },
                reply,
            )
        })?;
        let open_res = self.reply("bug44 open channel", open_rx)?;
        let temp_id = open_res.channel_id;
        self.until("bug44 pending offer on acceptor", |s| {
            Ok(s.runtime
                .nodes
                .borrow()
                .get(b)
                .is_some_and(|slot| slot.pending_channels.contains(&temp_id))
                .then_some(()))
        })?;
        let accept_rx = self.accept_open(b, temp_id, FUNDING_AMOUNT)?;
        let accepted = self.reply("bug44 accept channel", accept_rx)?;
        let real_ch_id = accepted.new_channel_id;
        let risk = self.until("bug44 AwaitingChannelReady with signed commitment", |s| {
            let Some(st) = s.runtime.channel(a, &real_ch_id) else {
                return Ok(None);
            };
            if matches!(st.state, fnn::fiber::ChannelState::AwaitingChannelReady(_))
                && st.latest_commitment_transaction().is_some()
            {
                return Ok(Some(st.is_risk_of_penalty()));
            }
            Ok(None)
        })?;
        block_ready.heal(&mut self.runtime);
        let _ = Fault::Disconnect(a, b).inject(&mut self.runtime)?;
        self.until("bug44 channel finishes opening cleanly", |s| {
            Ok(s.runtime.channel_online(a, b, &real_ch_id).then_some(()))
        })?;
        ensure!(
            risk,
            "Bug #44 VIOLATION: AwaitingChannelReady channel with signed commitment returned is_risk_of_penalty() == false"
        );
        self.coverage.hit("swarm_bug44_early_opening_is_risk_of_penalty");
        Ok(())
    }
}
