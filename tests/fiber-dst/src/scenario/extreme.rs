//! Milestone 4 (Red Team 3) extreme adversarial boundary scenarios:
//!
//! - `extreme-high-density-htlc-force-close`: 64 mixed in-flight TLCs (32 preimage-claimed + 32
//!   expiring) on a single channel followed by force-close and real RISC-V commitment settlement +
//!   multi-page watchtower scan.
//! - `extreme-deep-reorg-multi-channel`: 3-node multi-channel topology undergoing a 5-block deep
//!   chain reorg (`reorg_depth_blocks(5)`) with competing fork re-mining and watchtower recovery.
//! - `extreme-cascade-force-close-split-brain-rbf`: 4-node 3-hop path (`A->B->C->D`) with
//!   concurrent force-close cascade across all 3 hops + persistent `IndexerLag(8)` split-brain +
//!   3-consecutive `-1111` RBF fee-spike storm.
//! - `extreme-clock-skew-eclipse-conflicting-rpc`: 3-node topology under ±10-15min clock skew +
//!   ±120s mid-flight NTP jump + one-way eclipse partition + same-tick conflicting RPC burst
//!   (`SettleInvoice` + `CancelInvoice` + `Shutdown(coop)` + `Shutdown(force)`).

use anyhow::{anyhow, ensure, Context, Result};
use fnn::fiber::channel::{ChannelCommand, ChannelCommandWithId, ShutdownCommand};
use fnn::fiber::network::OpenChannelCommand;
use fnn::fiber::types::Hash256;
use fnn::fiber::{FiberActorCommand, HashAlgorithm, PaymentStatus};
use fnn::invoice::{CkbInvoiceStatus, InvoiceStore};
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

use crate::chain_fault::ChainFault;
use crate::scenario::faults::Fault;
use crate::scenario::{receive, Driver, FUNDING_AMOUNT};

impl Driver {
    /// Milestone 4.3a: 64 mixed in-flight TLCs force-closed and settled through real RISC-V
    /// `commitment-lock` scripts + watchtower settlement.
    pub(super) fn extreme_high_density_htlc_force_close(&mut self, seed: u64) -> Result<()> {
        let mut rng = StdRng::seed_from_u64(seed ^ 0x4d34_4854_4c43_3634);
        self.start_watchtowers([0, 1])?;
        self.protect_open(0, 1)?;

        let funding_amount = FUNDING_AMOUNT * 20;
        let reply = self.runtime.request(0, |reply| {
            FiberActorCommand::OpenChannel(
                OpenChannelCommand {
                    pubkey: self.runtime.peers[1],
                    funding_amount,
                    public: true,
                    one_way: false,
                    shutdown_script: None,
                    funding_udt_type_script: None,
                    commitment_fee_rate: None,
                    commitment_delay_epoch: None,
                    funding_fee_rate: None,
                    tlc_expiry_delta: None,
                    tlc_min_value: None,
                    tlc_fee_proportional_millionths: Some(0),
                    max_tlc_value_in_flight: Some(funding_amount),
                    max_tlc_number_in_flight: Some(125),
                },
                reply,
            )
        })?;
        let temp = self
            .reply("open high-density HTLC channel", reply)?
            .channel_id;
        self.until("acceptor receives high-density offer", |s| {
            Ok(s.runtime.nodes.borrow()[1]
                .pending_channels
                .contains(&temp)
                .then_some(()))
        })?;
        let acc = self.accept_open(1, temp, funding_amount)?;
        let ch = self
            .reply("accept high-density channel", acc)?
            .new_channel_id;
        self.wait_online(0, 1, &ch)?;

        let funding = self
            .runtime
            .channel(0, &ch)
            .context("missing high-density channel")?
            .get_funding_transaction_outpoint()
            .context("missing high-density funding outpoint")?;

        // Pile 64 concurrent hold TLCs on the same channel (32 preimage-known for claim + 32
        // expiring).
        self.advance_clock_by(60_000);
        let total_tlcs = 64usize;
        let mut hashes = Vec::with_capacity(total_tlcs);
        for idx in 0..total_tlcs {
            let pre = Hash256::from(rng.random::<[u8; 32]>());
            let hash: Hash256 = HashAlgorithm::CkbHash.hash(pre).into();
            let inv = self.create_public_hold_invoice(1, 20_000 + (idx as u128) * 100, hash)?;
            self.send_direct_routed_payment(
                0,
                1,
                funding.clone(),
                inv,
                20_000 + (idx as u128) * 100,
                hash,
            )?;
            hashes.push((hash, pre));
            // Pace slightly every 8 TLCs so commitment rounds stay deterministic and responsive.
            if (idx + 1) % 8 == 0 {
                let target = idx + 1;
                self.until("batch of high-density TLCs committed", |s| {
                    let count = s
                        .runtime
                        .channel(1, &ch)
                        .map(|st| st.tlc_state.received_tlcs.tlcs.len())
                        .unwrap_or(0);
                    Ok((count >= target).then_some(()))
                })?;
            }
        }
        self.until("all 64 TLCs committed in-flight on channel", |s| {
            let count = s
                .runtime
                .channel(1, &ch)
                .map(|st| st.tlc_state.received_tlcs.tlcs.len())
                .unwrap_or(0);
            Ok((count == total_tlcs).then_some(()))
        })?;

        // Reveal preimages to node 1's watchtower for the first 32 TLCs before force-closing.
        {
            use fnn::watchtower::WatchtowerStore;
            let store = self.runtime.store(1)?;
            for (hash, pre) in hashes.iter().take(32) {
                store.insert_watch_preimage(fnn::fiber_types::NodeId::local(), *hash, *pre);
            }
        }

        // Force-close with 64 live TLCs in flight.
        let mut force = self.runtime.request(0, |reply| {
            FiberActorCommand::ControlFiberChannel(ChannelCommandWithId {
                channel_id: ch,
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
        self.until("high-density force close submitted", |_| {
            receive(&mut force)?
                .transpose()
                .map_err(|e| anyhow!("force close: {e}"))
        })?;

        let commitment = self.until("high-density commitment on chain", |s| {
            Ok(s.runtime.chain.confirmed_spend(&funding))
        })?;
        let check = self.runtime.request(1, |reply| {
            FiberActorCommand::CheckChannelShutdown(ch, reply)
        })?;
        self.reply("remote observes high-density force close", check)?;
        // First run node 1's watchtower BEFORE `max_expiry` so the 32 preimage-known TLCs can
        // be claimed on-chain via preimage witness, then advance past `max_expiry` to settle the
        // remaining 32 expiring TLCs via real RISC-V commitment-lock witness.
        for _ in 0..8 {
            let _ = self.watchtower_check(1);
            self.step()?;
        }
        let max_expiry = self
            .runtime
            .channel(0, &ch)
            .and_then(|st| st.tlc_state.all_tlcs().map(|t| t.expiry).max())
            .unwrap_or_else(fnn::now_timestamp_as_millis_u64);
        self.advance_clock_past(max_expiry);
        let spend = self.finish_onchain_close([0, 1], ch, commitment)?;
        crate::oracle::ConsistencyOracle::audit(&self.runtime, &[], &[])?;

        self.runtime.note(format_args!(
            "extreme high-density HTLC force-close passed tlcs={total_tlcs} commitment={commitment} spend={spend}"
        ));
        self.coverage.hit("extreme_high_density_htlc_force_close");
        Ok(())
    }

    /// Milestone 4.3b: 5-block deep chain reorg across a 3-node multi-channel topology.
    pub(super) fn extreme_deep_reorg_multi_channel(&mut self, seed: u64) -> Result<()> {
        let mut rng = StdRng::seed_from_u64(seed ^ 0x4d34_5245_4f52_4735);
        self.start_watchtowers([0, 1])?;
        self.start_watchtowers([1, 2])?;

        let ch01 = self.public_edge(0, 1, FUNDING_AMOUNT * 2, 0)?.channel;
        let ch12 = self.public_edge(1, 2, FUNDING_AMOUNT * 2, 0)?.channel;
        let funding01 = self
            .runtime
            .channel(0, &ch01)
            .context("missing ch01")?
            .get_funding_transaction_outpoint()
            .context("missing ch01 funding outpoint")?;

        // Advance virtual clock by 60s (6 blocks) so funding transactions sit >5 blocks deep
        // before force-closing ch01 and triggering the 5-block deep reorg.
        self.advance_clock_by(60_000);
        let pre = Hash256::from(rng.random::<[u8; 32]>());
        let hash: Hash256 = HashAlgorithm::CkbHash.hash(pre).into();
        let inv = self.create_public_hold_invoice(1, 100_000, hash)?;
        self.send_direct_routed_payment(0, 1, funding01.clone(), inv, 100_000, hash)?;
        self.until("deep-reorg hold TLC committed", |s| {
            Ok(
                (s.runtime.store(1)?.get_invoice_status(&hash) == Some(CkbInvoiceStatus::Received))
                    .then_some(()),
            )
        })?;

        let mut force = self.runtime.request(0, |reply| {
            FiberActorCommand::ControlFiberChannel(ChannelCommandWithId {
                channel_id: ch01,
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
        self.until("deep-reorg force close submitted", |_| {
            receive(&mut force)?
                .transpose()
                .map_err(|e| anyhow!("force close: {e}"))
        })?;
        let commitment = self.until("deep-reorg commitment confirmed", |s| {
            Ok(s.runtime.chain.confirmed_spend(&funding01))
        })?;

        // Trigger a 5-block deep chain reorg rolling back recent committed transactions.
        let reorged = self.runtime.chain.reorg_depth_blocks(5);
        ensure!(
            !reorged.is_empty(),
            "deep 5-block reorg unexpectedly rolled back 0 transactions"
        );
        for _ in 0..4 {
            self.step()?;
        }
        // Re-commit rolled-back transactions in chronological order (oldest first so parent
        // funding/input transactions confirm before child commitments).
        for tx_hash in reorged.iter().rev() {
            let _ = self.runtime.chain.commit_staged_tx(*tx_hash);
        }
        let check = self.runtime.request(1, |reply| {
            FiberActorCommand::CheckChannelShutdown(ch01, reply)
        })?;
        self.reply("remote observes ch01 force close after reorg", check)?;
        let max_expiry = self
            .runtime
            .channel(0, &ch01)
            .and_then(|st| st.tlc_state.all_tlcs().map(|t| t.expiry).max())
            .unwrap_or_else(fnn::now_timestamp_as_millis_u64);
        self.advance_clock_past(max_expiry);
        let _spend = self.finish_onchain_close([0, 1], ch01, commitment)?;

        // Verify sibling channel ch12 remains healthy and routable after the 5-block reorg.
        ensure!(
            self.runtime.channel_online(1, 2, &ch12),
            "sibling channel ch12 disrupted by 5-block deep reorg"
        );
        let funding12 = self
            .runtime
            .channel(1, &ch12)
            .context("missing ch12")?
            .get_funding_transaction_outpoint()
            .context("missing ch12 funding outpoint")?;
        let pre2 = Hash256::from(rng.random::<[u8; 32]>());
        let hash2: Hash256 = HashAlgorithm::CkbHash.hash(pre2).into();
        let inv2 = self.create_public_hold_invoice(2, 50_000, hash2)?;
        self.send_direct_routed_payment(1, 2, funding12, inv2, 50_000, hash2)?;
        self.until("post-reorg payment arrives on ch12", |s| {
            Ok(
                (s.runtime.store(2)?.get_invoice_status(&hash2)
                    == Some(CkbInvoiceStatus::Received))
                .then_some(()),
            )
        })?;
        let mut settle2 = self.runtime.request(2, |reply| {
            FiberActorCommand::SettleInvoice(hash2, pre2, reply)
        })?;
        self.until("post-reorg settle", |_| {
            receive(&mut settle2)?
                .transpose()
                .map_err(|e| anyhow!("settle ch12: {e:?}"))
        })?;
        self.until("post-reorg payment succeeds on ch12", |s| {
            Ok(
                (s.runtime.payment_status(1, hash2) == Some(PaymentStatus::Success)
                    && [1, 2].into_iter().all(|n| {
                        s.runtime
                            .channel(n, &ch12)
                            .is_some_and(|st| !st.any_tlc_pending() && !st.tlc_state.waiting_ack)
                    }))
                .then_some(()),
            )
        })?;

        self.runtime.note(format_args!(
            "extreme 5-block deep reorg passed reorged_txs={} commitment={commitment}",
            reorged.len()
        ));
        self.coverage.hit("extreme_deep_reorg_multi_channel");
        Ok(())
    }

    /// Milestone 4.3c: 4-node 3-hop (`A->B->C->D`) concurrent force-close cascade under
    /// persistent `IndexerLag(8)` split-brain + 3-consecutive `-1111` RBF fee-spike storm.
    pub(super) fn extreme_cascade_force_close_split_brain_rbf(&mut self, seed: u64) -> Result<()> {
        let mut rng = StdRng::seed_from_u64(seed ^ 0x4d34_4341_5343_4144);
        self.start_watchtowers([0, 1])?;
        self.start_watchtowers([2, 3])?;

        let ch01 = self.public_edge(0, 1, FUNDING_AMOUNT * 2, 0)?.channel;
        let ch12 = self.public_edge(1, 2, FUNDING_AMOUNT * 2, 0)?.channel;
        let ch23 = self.public_edge(2, 3, FUNDING_AMOUNT * 2, 0)?.channel;

        let funding01 = self
            .runtime
            .channel(0, &ch01)
            .context("missing ch01")?
            .get_funding_transaction_outpoint()
            .context("missing ch01 funding outpoint")?;
        let funding12 = self
            .runtime
            .channel(1, &ch12)
            .context("missing ch12")?
            .get_funding_transaction_outpoint()
            .context("missing ch12 funding outpoint")?;
        let funding23 = self
            .runtime
            .channel(2, &ch23)
            .context("missing ch23")?
            .get_funding_transaction_outpoint()
            .context("missing ch23 funding outpoint")?;

        // Send a 3-hop hold payment A -> B -> C -> D via explicit 3-hop router so all 3 hops
        // hold live in-flight TLCs deterministically.
        // Advance virtual clock by 60s (6 blocks) so funding transactions sit >5 blocks deep
        // before force-closing ch01 and triggering the 5-block deep reorg.
        self.advance_clock_by(60_000);
        let pre = Hash256::from(rng.random::<[u8; 32]>());
        let hash: Hash256 = HashAlgorithm::CkbHash.hash(pre).into();
        let inv = self.create_public_hold_invoice(3, 100_000, hash)?;
        let delta = fnn::fiber::config::DEFAULT_TLC_EXPIRY_DELTA;
        let final_delta = fnn::fiber::config::DEFAULT_FINAL_TLC_EXPIRY_DELTA;
        let pay_reply = self.runtime.request(0, |reply| {
            FiberActorCommand::SendPaymentWithRouter(
                fnn::fiber::payment::SendPaymentWithRouterCommand {
                    invoice: Some(inv),
                    router: vec![
                        fnn::fiber_types::RouterHop {
                            target: self.runtime.peers[1],
                            channel_outpoint: funding01.clone(),
                            amount_received: 100_000,
                            incoming_tlc_expiry: final_delta + delta * 2,
                        },
                        fnn::fiber_types::RouterHop {
                            target: self.runtime.peers[2],
                            channel_outpoint: funding12.clone(),
                            amount_received: 100_000,
                            incoming_tlc_expiry: final_delta + delta,
                        },
                        fnn::fiber_types::RouterHop {
                            target: self.runtime.peers[3],
                            channel_outpoint: funding23.clone(),
                            amount_received: 100_000,
                            incoming_tlc_expiry: final_delta,
                        },
                    ],
                    ..Default::default()
                },
                reply,
            )
        })?;
        let sent = self
            .reply("3-hop cascade payment submit", pay_reply)?
            .payment_hash;
        ensure!(sent == hash);
        self.until("3-hop hold payment reaches D", |s| {
            Ok(
                (s.runtime.store(3)?.get_invoice_status(&hash) == Some(CkbInvoiceStatus::Received))
                    .then_some(()),
            )
        })?;

        // Inject persistent IndexerLag(8) split-brain on relay B + 3-consecutive -1111 RBF storm
        // + mempool min_fee_rate spike (5000 shannons/KB -> real -1104 rejections).
        let lag = Fault::Chain {
            node: 1,
            request: None,
            fault: ChainFault::IndexerLag(8),
        }
        .inject(&mut self.runtime)?;
        self.runtime.chain.arm_rbf_storm(3);
        self.runtime.chain.set_min_fee_rate(5_000);

        // Trigger concurrent force-close cascade across all 3 hops in the same simulation tick!
        let mut replies = Vec::new();
        for (node, ch) in [(0, ch01), (1, ch12), (2, ch23)] {
            let rx = self.runtime.request(node, |reply| {
                FiberActorCommand::ControlFiberChannel(ChannelCommandWithId {
                    channel_id: ch,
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
            replies.push(rx);
        }
        for mut rx in replies {
            self.until("cascade force close submitted", |_| {
                receive(&mut rx)?
                    .transpose()
                    .map_err(|e| anyhow!("cascade force close: {e}"))
            })?;
        }

        // Let split-brain lag, -1104 min_fee_rate spike & RBF storm run for several ticks, then
        // verify -1104 actually fired before healing lag and normalizing mempool fee rate.
        for _ in 0..8 {
            self.step()?;
        }
        ensure!(
            self.runtime.chain.min_fee_rate_rejections() > 0,
            "expected dynamic min_fee_rate spike (5000 shannons/KB) to trigger >= 1 -1104 rejection"
        );
        self.runtime.chain.set_min_fee_rate(1_000);
        // Keep `IndexerLag(8)` active on relay B while `c01` retries after `-1104` and confirms
        // (split-brain during confirmation), then heal lag so relay B catches up and settles.
        let retry_deadline = self.runtime.elapsed() + std::time::Duration::from_secs(75);
        let c01 = loop {
            if let Some(hash) = self.runtime.chain.confirmed_spend(&funding01) {
                break hash;
            }
            ensure!(
                self.runtime.elapsed() < retry_deadline,
                "timed out waiting for c01 commitment on chain after -1104 fee spike cleared"
            );
            self.step()?;
        };
        lag.heal(&mut self.runtime);
        let c12 = self.until("c12 commitment on chain", |s| {
            Ok(s.runtime.chain.confirmed_spend(&funding12))
        })?;
        let c23 = self.until("c23 commitment on chain", |s| {
            Ok(s.runtime.chain.confirmed_spend(&funding23))
        })?;
        for (peer, ch) in [(1, ch01), (2, ch12), (3, ch23)] {
            let check = self.runtime.request(peer, |reply| {
                FiberActorCommand::CheckChannelShutdown(ch, reply)
            })?;
            self.reply("cascade remote observes force close", check)?;
        }
        let max_expiry = [(0, ch01), (1, ch12), (2, ch23)]
            .into_iter()
            .filter_map(|(n, ch)| {
                self.runtime
                    .channel(n, &ch)
                    .and_then(|st| st.tlc_state.all_tlcs().map(|t| t.expiry).max())
            })
            .max()
            .unwrap_or_else(fnn::now_timestamp_as_millis_u64);
        self.advance_clock_past(max_expiry);
        let _ = self.finish_onchain_close([0, 1], ch01, c01)?;
        let _ = self.finish_onchain_close([1, 2], ch12, c12)?;
        let _ = self.finish_onchain_close([2, 3], ch23, c23)?;
        ensure!(
            self.runtime.chain.rbf_storm_remaining() == 0,
            "expected 3-consecutive -1111 RBF storm to fully fire, remaining={}",
            self.runtime.chain.rbf_storm_remaining()
        );

        self.runtime.note(format_args!(
            "extreme 3-hop cascade force-close + IndexerLag(8) + RBF storm passed rbf_remaining={}",
            self.runtime.chain.rbf_storm_remaining()
        ));
        self.coverage
            .hit("extreme_cascade_force_close_split_brain_rbf");
        Ok(())
    }

    /// Milestone 4.4: Large asymmetric clock skew (±10..15min) + ±120s mid-flight NTP jump +
    /// extended one-way eclipse + same-tick conflicting RPC burst (`SettleInvoice` +
    /// `CancelInvoice` + `Shutdown(coop)` + `Shutdown(force)`).
    pub(super) fn extreme_clock_skew_eclipse_conflicting_rpc(&mut self, seed: u64) -> Result<()> {
        let mut rng = StdRng::seed_from_u64(seed ^ 0x4d34_434c_4b52_5043);
        self.start_watchtowers([0, 1])?;
        self.start_watchtowers([1, 2])?;

        let primary = self.public_edge(0, 1, FUNDING_AMOUNT * 2, 0)?.channel;
        let secondary = self.public_edge(1, 2, FUNDING_AMOUNT * 2, 0)?.channel;
        let funding_primary = self
            .runtime
            .channel(0, &primary)
            .context("missing primary")?
            .get_funding_transaction_outpoint()
            .context("missing primary outpoint")?;
        let funding_secondary = self
            .runtime
            .channel(1, &secondary)
            .context("missing secondary")?
            .get_funding_transaction_outpoint()
            .context("missing secondary outpoint")?;

        // 1. Apply ±10..15min asymmetric clock skew across nodes A, B, and C.
        self.set_node_clock_skew(0, 600_000);
        self.set_node_clock_skew(1, -300_000);
        self.set_node_clock_skew(2, -900_000);

        // 2. Start a hold payment on primary while triggering a one-way eclipse on B -> C and a
        //    mid-flight -120s NTP jump on A.
        // Advance virtual clock by 60s (6 blocks) so funding transactions sit >5 blocks deep
        // before force-closing ch01 and triggering the 5-block deep reorg.
        self.advance_clock_by(60_000);
        let pre = Hash256::from(rng.random::<[u8; 32]>());
        let hash: Hash256 = HashAlgorithm::CkbHash.hash(pre).into();
        let inv = self.create_public_hold_invoice(1, 50_000, hash)?;
        self.send_direct_routed_payment(0, 1, funding_primary, inv, 50_000, hash)?;
        self.until("skewed hold payment reaches B", |s| {
            Ok(
                (s.runtime.store(1)?.get_invoice_status(&hash) == Some(CkbInvoiceStatus::Received))
                    .then_some(()),
            )
        })?;

        let eclipse = Fault::Partition {
            from: 1,
            to: 2,
            one_way: true,
        }
        .inject(&mut self.runtime)?;
        self.set_node_clock_skew(0, 480_000); // -120s NTP jump mid-flight

        // 3. Same-tick conflicting RPC burst:
        //    - SettleInvoice + CancelInvoice on the same live hold invoice `hash` on node B;
        //    - Shutdown(force) + Shutdown(coop) on `secondary` on node B.
        let mut settle_rx = self.runtime.request(1, |reply| {
            FiberActorCommand::SettleInvoice(hash, pre, reply)
        })?;
        let mut cancel_rx = self
            .runtime
            .request(1, |reply| FiberActorCommand::CancelInvoice(hash, reply))?;
        let mut force_rx = self.runtime.request(1, |reply| {
            FiberActorCommand::ControlFiberChannel(ChannelCommandWithId {
                channel_id: secondary,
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
        let mut coop_rx = self.runtime.request(1, |reply| {
            FiberActorCommand::ControlFiberChannel(ChannelCommandWithId {
                channel_id: secondary,
                command: ChannelCommand::Shutdown(
                    ShutdownCommand {
                        close_script: None,
                        fee_rate: None,
                        force: false,
                    },
                    reply,
                ),
            })
        })?;

        // Run under one-way eclipse for 60 ticks, then heal eclipse and clear clock skews.
        for _ in 0..60 {
            self.step()?;
        }
        eclipse.heal(&mut self.runtime);
        self.clear_node_clock_skews();

        // Drain all 4 conflicting RPC replies and assert mutual exclusion:
        // SettleInvoice and CancelInvoice must NOT both succeed, and at least one must succeed;
        // Shutdown(coop) / Shutdown(force) must have at least one succeed.
        let settle_res = self.until("settle rpc completed", |_| receive(&mut settle_rx))?;
        let cancel_res = self.until("cancel rpc completed", |_| receive(&mut cancel_rx))?;
        let coop_res = self.until("coop shutdown rpc completed", |_| receive(&mut coop_rx))?;
        let force_res = self.until("force shutdown rpc completed", |_| receive(&mut force_rx))?;
        ensure!(
            !(settle_res.is_ok() && cancel_res.is_ok()),
            "SettleInvoice and CancelInvoice must be mutually exclusive (both succeeded!)"
        );
        ensure!(
            settle_res.is_ok() || cancel_res.is_ok(),
            "at least one of SettleInvoice ({settle_res:?}) or CancelInvoice ({cancel_res:?}) must succeed"
        );
        ensure!(
            coop_res.is_ok() || force_res.is_ok(),
            "at least one of Shutdown(coop) ({coop_res:?}) or Shutdown(force) ({force_res:?}) must succeed"
        );

        // Verify payment reaches a clean terminal state (Success or Failed) and secondary closes.
        let status = self.until("conflicting-rpc payment terminal", |s| {
            Ok(s.runtime
                .payment_status(0, hash)
                .filter(|st| matches!(st, PaymentStatus::Success | PaymentStatus::Failed)))
        })?;
        let sec_commit = self.until("secondary commitment on chain", |s| {
            Ok(s.runtime.chain.confirmed_spend(&funding_secondary))
        })?;
        let check = self.runtime.request(2, |reply| {
            FiberActorCommand::CheckChannelShutdown(secondary, reply)
        })?;
        self.reply("remote observes secondary force close", check)?;
        self.advance_clock_by(120_000);
        let _ = self.finish_onchain_close([1, 2], secondary, sec_commit)?;
        ensure!(
            self.runtime.channel_online(0, 1, &primary),
            "primary channel must remain online after conflicting RPC burst"
        );
        crate::oracle::ConsistencyOracle::audit(&self.runtime, &[], &[])?;

        self.runtime.note(format_args!(
            "extreme clock-skew + one-way eclipse + conflicting RPC burst passed payment_status={status:?}"
        ));
        self.coverage
            .hit("extreme_clock_skew_eclipse_conflicting_rpc");
        Ok(())
    }
}
