//! Targeted adversarial DST probes closing the review & upstream blind spots:
//! 1. `SplitWriteHoldCrash`: SQLite failure between `remove_payment_hold_tlc` and channel state save.
//! 2. `OfferCollisionWatchtower`: malicious `OpenChannelV2` colliding with an active channel ID
//!    must not prune the active channel's watchtower entry when the unaccepted offer expires.
//! 3. `ManualAcceptDefaultTtl`: ordinary manual-accept offer must survive past the 5-minute
//!    external-funding timeout under default config.
//! 4. `OfflineSyncingDisconnectNoFalseForceClose`: second disconnect during `Syncing` after an
//!    offline interval must not charge offline time to `paused_peer_response_wait_ms`.
//! 5. `SameNumberResignPreservesDeadline`: reconnect re-signing the same unacknowledged commitment
//!    number must preserve the original cumulative `PEER_CHANNEL_RESPONSE_TIMEOUT` deadline.
//! 6. `FinalizedForceCloseHostedTenantIdle`: finalized force-closed hosted tenant channel with a
//!    retained TLC settled on-chain must allow the tenant to become idle and be evicted.

use anyhow::{ensure, Context, Result};
use ckb_types::core::EpochNumberWithFraction;
use fnn::fiber::channel::{
    ChannelActorStateStore, ChannelCommand, ChannelCommandWithId, DEFAULT_COMMITMENT_FEE_RATE,
    DEFAULT_FEE_RATE, MAX_TLC_NUMBER_IN_FLIGHT, MIN_COMMITMENT_DELAY_EPOCHS,
    PEER_CHANNEL_RESPONSE_TIMEOUT,
};
use fnn::fiber::network::get_chain_hash;
use fnn::fiber::payment::SendPaymentCommand;
use fnn::fiber::types::{ChannelFlags, FiberMessage, OpenChannelV2};
use fnn::fiber::{
    ChannelConnectivityState, ChannelState, FiberActorCommand, Hash256, HashAlgorithm,
    PaymentStatus, Privkey,
};
use fnn::fiber_types::schema::{CHANNEL_ACTOR_STATE_PREFIX, CKB_INVOICE_STATUS_PREFIX};
use fnn::fiber_types::CloseFlags;
use fnn::invoice::{CkbInvoiceStatus, InvoiceStore};
use fnn::lsp::LspServiceMessage;

use crate::host::{AdversarialDelayRule, FrameKindFilter, FrameMatcher, InjectedWireAction};
use crate::lsp::WalletCommand;
use crate::oracle::{
    ConsistencyOracle, Endpoint, HostedTenantIdleOracle, WatchtowerWatchSetOracle,
};
use crate::sqlite_vfs::{BatchTarget, DiskFault};

use super::faults::Fault;
use super::funding::OpeningFault;
use super::{Driver, HardeningProbe, FUNDING_AMOUNT};

const TENANT_FUNDING_AMOUNT: u128 = 50_000 * 100_000_000;
const MANUAL_ACCEPT_WAIT_MS: u64 = 6 * 60 * 1_000;

impl Driver {
    pub(super) fn run_hardening_probe(&mut self, probe: HardeningProbe) -> Result<()> {
        match probe {
            HardeningProbe::SplitWriteHoldCrash => self.probe_split_write_hold_crash(),
            HardeningProbe::OfferCollisionWatchtower => self.probe_offer_collision_watchtower(),
            HardeningProbe::ManualAcceptDefaultTtl => self.probe_manual_accept_default_ttl(),
            HardeningProbe::OfflineSyncingDisconnectNoFalseForceClose => {
                self.probe_offline_syncing_disconnect_no_false_force_close()
            }
            HardeningProbe::SameNumberResignPreservesDeadline => {
                self.probe_same_number_resign_preserves_deadline()
            }
            HardeningProbe::FinalizedForceCloseHostedTenantIdle => {
                self.probe_finalized_force_close_hosted_tenant_idle()
            }
            HardeningProbe::UpstreamForceClosePreimageRelay => {
                self.probe_upstream_force_close_preimage_relay()
            }
            HardeningProbe::CoopCloseReorgPreservesWatch => {
                self.probe_coop_close_reorg_preserves_watch()
            }
            HardeningProbe::MppSplitWriteHoldRecovery => self.probe_mpp_split_write_hold_recovery(),
            HardeningProbe::IndependentCommitAndShutdownDeadlines => {
                self.probe_independent_commit_and_shutdown_deadlines()
            }
            HardeningProbe::ExternalSignerResignPreservesDeadline => {
                self.probe_external_signer_resign_preserves_deadline()
            }
            HardeningProbe::HostedTenantPendingDeliveryBlocksEviction => {
                self.probe_hosted_tenant_pending_delivery_blocks_eviction()
            }
            HardeningProbe::OrphanHoldRowCleanedAfterRestart => {
                self.probe_orphan_hold_row_cleaned_after_restart()
            }
            HardeningProbe::SingleCloseNotificationOnDualObservation => {
                self.probe_single_close_notification_on_dual_observation()
            }
            HardeningProbe::ExpiredOfferRejectedOnDirectAccept => {
                self.probe_expired_offer_rejected_on_direct_accept()
            }
            HardeningProbe::SdkOversizedSnapshotBoundedBeforeRefundScan => {
                self.probe_sdk_oversized_snapshot_bounded_before_refund_scan()
            }
            HardeningProbe::CrossAssetForceCloseMppSettlement => {
                self.probe_cross_asset_force_close_mpp_settlement()
            }
            HardeningProbe::ShutdownHoldInvoiceExpiredSettle => {
                self.probe_shutdown_hold_invoice_expired_settle()
            }
            HardeningProbe::PreValidationStoreWritesAndHoldPreimage => {
                self.probe_pre_validation_store_writes_and_hold_preimage()
            }
            HardeningProbe::UnboundedCommitmentFeeRateBlocksShutdown => {
                self.probe_unbounded_commitment_fee_rate_blocks_shutdown()
            }
            HardeningProbe::OversizedPeerCloseScriptInflatesFee => {
                self.probe_oversized_peer_close_script_inflates_fee()
            }
        }
    }

    /// Probe 1: Crash between `remove_payment_hold_tlc` and channel state persistence during
    /// hold-invoice settlement must not orphan the `Received` invoice without its hold record.
    fn probe_split_write_hold_crash(&mut self) -> Result<()> {
        let ch = self
            .open_between(0, 1, FUNDING_AMOUNT, 0, false, OpeningFault::None)?
            .channel;
        let funding = self
            .runtime
            .channel(0, &ch)
            .context("missing opener channel state")?
            .get_funding_transaction_outpoint()
            .context("missing funding outpoint")?;

        let preimage = Hash256::from([0xE1; 32]);
        let payment_hash: Hash256 = HashAlgorithm::CkbHash.hash(preimage).into();
        let amount = 500 * 100_000_000;
        let invoice = self.create_public_hold_invoice(1, amount, payment_hash)?;
        self.send_direct_routed_payment(0, 1, funding, invoice, amount, payment_hash)?;

        self.until("Node 1 persists hold TLC and marks invoice Received", |s| {
            let store = s.runtime.store(1)?;
            let received =
                store.get_invoice_status(&payment_hash) == Some(CkbInvoiceStatus::Received);
            let has_hold = !store.get_payment_hold_tlcs(payment_hash).is_empty();
            let committed = s.runtime.channel(1, &ch).is_some_and(|st| {
                !st.tlc_state.waiting_ack
                    && st
                        .tlc_state
                        .all_tlcs()
                        .any(|tlc| tlc.payment_hash == payment_hash)
            });
            Ok((received && has_hold && committed).then_some(()))
        })?;

        // Arm a targeted SQLite WriteIo fault on Node 1's next CHANNEL_ACTOR_STATE_PREFIX batch.
        // Because `remove_payment_hold_tlc` commits directly (outside the channel-state batch),
        // it persists first while the subsequent channel-state save aborts with SQLITE_IOERR_WRITE.
        self.runtime.disks[1].arm_batch(
            DiskFault::WriteIo,
            BatchTarget {
                put_prefix: Some(vec![CHANNEL_ACTOR_STATE_PREFIX]),
                delete_prefix: None,
            },
        );
        let _settle_reply = self.runtime.request(1, |reply| {
            FiberActorCommand::SettleInvoice(payment_hash, preimage, reply)
        })?;
        self.until(
            "Node 1 hits SQLite WriteIo on channel state save after deleting hold",
            |s| Ok(s.runtime.disks[1].hit().is_some().then_some(())),
        )?;

        // Simulate abrupt power loss right after the split write failure, clear disk fault, and
        // restart Node 1 from the real on-chain/SQLite state.
        let crash = Fault::Crash(1).inject(&mut self.runtime)?;
        self.runtime.disks[1].clear();
        for _ in 0..5 {
            self.step()?;
        }
        crash.heal(&mut self.runtime);

        self.until("Node 1 restarts and reconnects to Node 0", |s| {
            Ok((s.runtime.node_available(1) && s.runtime.link(0, 1)).then_some(()))
        })?;
        self.wait_online(0, 1, &ch)?;
        self.trigger_channel_maintenance([0, 1])?;

        self.until(
            "Node 0 payment still settles to Success after split-write crash on Node 1",
            |s| {
                if s.runtime.elapsed().as_millis().is_multiple_of(100) {
                    s.trigger_channel_maintenance([0, 1])?;
                }
                let paid = s.runtime.store(1)?.get_invoice_status(&payment_hash)
                    == Some(CkbInvoiceStatus::Paid);
                let ok = s.runtime.payment_status(0, payment_hash) == Some(PaymentStatus::Success);
                Ok((paid && ok).then_some(()))
            },
        )?;
        self.runtime.note("Probe SplitWriteHoldCrash passed");
        Ok(())
    }

    /// PR #1798 Issue #4: Crash after removing the last `payment_hold_tlc` row and failing
    /// `CKB_INVOICE_STATUS_PREFIX` persistence (`expire_received_invoice_if_unfulfillable`) must
    /// still recover the invoice to `Expired` on restart rather than stranding it in `Received`
    /// with zero claimable TLCs.
    pub(super) fn hold_expiry_split_write_crash(&mut self) -> Result<()> {
        let ch = self
            .open_between(0, 1, FUNDING_AMOUNT, 0, false, OpeningFault::None)?
            .channel;
        let funding = self
            .runtime
            .channel(0, &ch)
            .context("missing opener channel state")?
            .get_funding_transaction_outpoint()
            .context("missing funding outpoint")?;

        let preimage = Hash256::from([0xE4; 32]);
        let payment_hash: Hash256 = HashAlgorithm::CkbHash.hash(preimage).into();
        let amount = 500 * 100_000_000;
        let invoice = self.create_public_hold_invoice(1, amount, payment_hash)?;
        self.send_direct_routed_payment(0, 1, funding, invoice, amount, payment_hash)?;

        let tlc_expiry =
            self.until("Node 1 persists hold TLC and marks invoice Received", |s| {
                let store = s.runtime.store(1)?;
                let received =
                    store.get_invoice_status(&payment_hash) == Some(CkbInvoiceStatus::Received);
                let has_hold = !store.get_payment_hold_tlcs(payment_hash).is_empty();
                let expiry = s.runtime.channel(1, &ch).and_then(|st| {
                    if st.tlc_state.waiting_ack {
                        return None;
                    }
                    st.tlc_state
                        .all_tlcs()
                        .find(|tlc| tlc.payment_hash == payment_hash)
                        .map(|tlc| tlc.expiry)
                });
                Ok((received && has_hold).then_some(expiry).flatten())
            })?;

        // Arm a targeted SQLite WriteIo fault on Node 1's next CKB_INVOICE_STATUS_PREFIX batch.
        // Advance into the receiver's safety window (15s before `tlc_expiry`) so Node 1 removes
        // the expiring hold TLC off-chain without triggering an initiator force-close on Node 0;
        // `remove_payment_hold_tlc` commits first while `expire_received_invoice_if_unfulfillable`
        // aborts with SQLITE_IOERR_WRITE.
        self.runtime.disks[1].arm_batch(
            DiskFault::WriteIo,
            BatchTarget {
                put_prefix: Some(vec![CKB_INVOICE_STATUS_PREFIX]),
                delete_prefix: None,
            },
        );
        self.advance_clock_past(tlc_expiry.saturating_sub(15_000));
        self.trigger_channel_maintenance([1])?;
        self.until(
            "Node 1 hits SQLite WriteIo on CKB_INVOICE_STATUS_PREFIX after removing last hold",
            |s| {
                if s.runtime.elapsed().as_millis().is_multiple_of(100) {
                    s.trigger_channel_maintenance([1])?;
                }
                Ok(s.runtime.disks[1].hit().is_some().then_some(()))
            },
        )?;

        // Simulate abrupt power loss right after the split write failure, clear disk fault, and
        // restart Node 1 from the real on-chain/SQLite state.
        let crash = Fault::Crash(1).inject(&mut self.runtime)?;
        self.runtime.disks[1].clear();
        for _ in 0..5 {
            self.step()?;
        }
        crash.heal(&mut self.runtime);

        self.until("Node 1 restarts and reconnects to Node 0", |s| {
            Ok((s.runtime.node_available(1) && s.runtime.link(0, 1)).then_some(()))
        })?;
        self.wait_online(0, 1, &ch)?;
        self.trigger_channel_maintenance([0, 1])?;

        self.until(
            "Node 0 payment finishes failing after hold TLC expiry",
            |s| {
                if s.runtime.elapsed().as_millis().is_multiple_of(100) {
                    s.trigger_channel_maintenance([0, 1])?;
                }
                Ok(
                    (s.runtime.payment_status(0, payment_hash) == Some(PaymentStatus::Failed))
                        .then_some(()),
                )
            },
        )?;
        for _ in 0..20 {
            self.step()?;
        }
        self.trigger_channel_maintenance([0, 1])?;
        for _ in 0..10 {
            self.step()?;
        }

        let store1 = self.runtime.store(1)?;
        let status = store1.get_invoice_status(&payment_hash);
        let holds = store1.get_payment_hold_tlcs(payment_hash);
        ensure!(
            holds.is_empty(),
            "expected no remaining payment_hold_tlcs after restart, found {holds:?}"
        );
        ensure!(
            status == Some(CkbInvoiceStatus::Expired),
            "BUG REPRODUCED (Issue #4): manual hold invoice {payment_hash} stuck in {status:?} after split-write crash during last-hold removal (holds={holds:?})"
        );
        ConsistencyOracle::audit(
            &self.runtime,
            &[(Endpoint::Public(0), Endpoint::Public(1), payment_hash)],
            &[],
        )?;
        self.runtime
            .note("Scenario HoldExpirySplitWriteCrash passed");
        Ok(())
    }

    /// Probe 2: A malicious `OpenChannelV2` whose `temporary_channel_id` collides with an active
    /// funded channel must not remove that active channel from the victim's watchtower when the
    /// unaccepted offer expires.
    /// Probe 2: A malicious peer injects an unaccepted `OpenChannelV2` reusing the predicted final
    /// `channel_id` of an in-flight channel before the victim rewrites `temp_id -> final_id`.
    /// Once the real channel reaches `ChannelReady` and is watched by the external watchtower,
    /// advancing past `funding_timeout_seconds` (24h) expires the colliding offer from
    /// `to_be_accepted_channels` and MUST NOT remove the active channel from the watchtower.
    fn probe_offer_collision_watchtower(&mut self) -> Result<()> {
        const FUNDING_TIMEOUT_EXPIRE_MS: u64 =
            (fnn::fiber::config::DEFAULT_FUNDING_TIMEOUT_SECONDS + 5) * 1_000;

        self.start_all_watchtowers(2)?;
        self.until("link 0-1 online", |s| {
            Ok(s.runtime.link(0, 1).then_some(()))
        })?;

        // Step 1: Node 0 opens a real channel to Node 1, while we defer `AcceptChannelV2` (1->0)
        // out-of-order for 80ms right before Node 1 accepts. Node 1 immediately computes `final_id`
        // while Node 0 still only knows `temp_id` (so `final_id` is NOT yet in Node 0's `channels`).
        let temp_id = self.begin_open(0, 1, FUNDING_AMOUNT, 0, false)?;
        let delay_accept = Fault::AdversarialDelayPeerFrame {
            from: 1,
            to: 0,
            rule: AdversarialDelayRule {
                matcher: FrameMatcher::channel(FrameKindFilter::AcceptChannelV2, temp_id),
                duration: std::time::Duration::from_millis(80),
                out_of_order: true,
                persistent: false,
            },
        }
        .inject(&mut self.runtime)?;
        let accept_reply = self.accept_open(1, temp_id, FUNDING_AMOUNT)?;
        let accepted = self.reply("Node 1 accepts ch01 and derives final_id", accept_reply)?;
        let ch01 = accepted.new_channel_id;
        ensure!(
            ch01 != temp_id,
            "expected rewritten final channel id distinct from temp_id"
        );
        self.until("AcceptChannelV2 deferred out-of-order on 1->0", |s| {
            Ok(delay_accept.hit(&s.runtime).then_some(()))
        })?;

        // Step 2: While Node 0 has not yet received AcceptChannelV2 (so `ch01` is not in Node 0's
        // channels), peer 1 injects a forged manual-accept OpenChannelV2 reusing `ch01` as its
        // temporary channel ID. Node 0 MUST insert `ch01` into `to_be_accepted_channels`.
        let temp_state = self
            .runtime
            .channel(0, &temp_id)
            .context("missing temp_id state on Node 0 before rewrite")?;
        let shutdown_script = temp_state.get_local_shutdown_script();
        let reserved_ckb_amount = temp_state.local_reserved_ckb_amount;
        let ch01_state_1 = self
            .runtime
            .channel(1, &ch01)
            .context("missing ch01 state on Node 1")?;
        let valid_nonce = ch01_state_1
            .session
            .remote_nonce
            .clone()
            .or_else(|| ch01_state_1.session.bootstrap_remote_nonce.clone())
            .context("missing valid PubNonce from ch01")?;
        let commitment_delay_epoch =
            EpochNumberWithFraction::new(MIN_COMMITMENT_DELAY_EPOCHS, 0, 1).full_value();

        let forged_open = OpenChannelV2 {
            chain_hash: get_chain_hash(),
            channel_id: ch01,
            funding_udt_type_script: None,
            funding_amount: FUNDING_AMOUNT,
            shutdown_script,
            reserved_ckb_amount,
            funding_fee_rate: DEFAULT_FEE_RATE,
            commitment_fee_rate: DEFAULT_COMMITMENT_FEE_RATE,
            commitment_delay_epoch,
            max_tlc_value_in_flight: FUNDING_AMOUNT,
            max_tlc_number_in_flight: MAX_TLC_NUMBER_IN_FLIGHT,
            funding_pubkey: Privkey::from([0x61; 32]).pubkey(),
            tlc_basepoint: Privkey::from([0x62; 32]).pubkey(),
            first_per_commitment_point: Privkey::from([0x63; 32]).pubkey(),
            second_per_commitment_point: Privkey::from([0x64; 32]).pubkey(),
            channel_announcement_nonce: None,
            initial_commitment_nonce: valid_nonce,
            channel_flags: ChannelFlags::empty(),
            channel_features: 1,
        };
        let sent_before = self.runtime.links[&(1, 0)].injected_sent();
        let flood = Fault::FloodWire {
            from: 1,
            to: 0,
            actions: vec![InjectedWireAction::SendFrame(
                FiberMessage::open_channel_v2(forged_open.clone()),
            )],
            allow_malformed_disconnect: false,
        }
        .inject(&mut self.runtime)?;
        self.until(
            "forged colliding OpenChannelV2 inserted into Node 0 to_be_accepted_channels",
            |s| {
                Ok((s.runtime.links[&(1, 0)].injected_sent() > sent_before
                    && s.runtime.nodes.borrow()[0].pending_channels.contains(&ch01))
                .then_some(()))
            },
        )?;
        flood.heal(&mut self.runtime);

        // Step 3: Heal delay rule and let the deferred AcceptChannelV2 arrive so `ch01` completes
        // funding into ChannelReady + external watchtower registration on Node 0 while the forged
        // colliding offer remains in Node 0's `to_be_accepted_channels`.
        delay_accept.heal(&mut self.runtime);
        self.until("ch01 reaches ChannelReady on both nodes", |s| {
            let ready = [0, 1].into_iter().all(|node| {
                s.runtime
                    .channel(node, &ch01)
                    .is_some_and(|st| st.state == ChannelState::ChannelReady)
            });
            Ok(ready.then_some(()))
        })?;
        self.drain_external_watchtowers()?;
        WatchtowerWatchSetOracle::audit(&self.runtime)?;

        // Step 4: Advance past `funding_timeout_seconds` (24h) so the colliding entry `ch01` in
        // Node 0's `to_be_accepted_channels` genuinely expires when a fresh offer triggers pruning.
        self.advance_clock_by(FUNDING_TIMEOUT_EXPIRE_MS);
        let trigger_id = Hash256::from([0xCC; 32]);
        let trigger_open = OpenChannelV2 {
            channel_id: trigger_id,
            ..forged_open
        };
        let sent_before_trigger = self.runtime.links[&(1, 0)].injected_sent();
        let trigger_flood = Fault::FloodWire {
            from: 1,
            to: 0,
            actions: vec![InjectedWireAction::SendFrame(
                FiberMessage::open_channel_v2(trigger_open),
            )],
            allow_malformed_disconnect: false,
        }
        .inject(&mut self.runtime)?;
        self.until(
            "fresh OpenChannelV2 triggers actual expiry pruning of colliding ch01 on Node 0",
            |s| {
                let nodes = s.runtime.nodes.borrow();
                Ok(
                    (s.runtime.links[&(1, 0)].injected_sent() > sent_before_trigger
                        && nodes[0].pending_channels.contains(&trigger_id)
                        && !nodes[0].pending_channels.contains(&ch01))
                    .then_some(()),
                )
            },
        )?;
        trigger_flood.heal(&mut self.runtime);

        // Step 5: Drain external watchtower RPCs and verify active `ch01` is STILL watched on Node 0!
        self.drain_external_watchtowers()?;
        WatchtowerWatchSetOracle::audit(&self.runtime)?;
        self.runtime.note("Probe OfferCollisionWatchtower passed");
        Ok(())
    }

    /// Probe 3: Under default configuration (`external_funding_timeout_seconds=300` vs
    /// `funding_timeout_seconds=86400`), an ordinary manual-accept offer must remain acceptable
    /// after 6 minutes instead of being pruned by the external-funding timeout.
    fn probe_manual_accept_default_ttl(&mut self) -> Result<()> {
        self.until("link 0-1 online", |s| {
            Ok(s.runtime.link(0, 1).then_some(()))
        })?;
        let temp_id = self.begin_open(0, 1, FUNDING_AMOUNT, 0, false)?;

        // Advance 6 minutes (> 300s external_funding_timeout, << 86400s funding_timeout) and run
        // maintenance pruning on the acceptor.
        self.advance_clock_by(MANUAL_ACCEPT_WAIT_MS);
        self.trigger_channel_maintenance([1])?;
        for _ in 0..10 {
            self.step()?;
        }

        let accept_reply = self.accept_open(1, temp_id, FUNDING_AMOUNT)?;
        let accepted = self.reply(
            "Node 1 accepts ordinary offer after 6 minutes",
            accept_reply,
        )?;
        let final_id = accepted.new_channel_id;
        self.until("manually accepted channel reaches ChannelReady", |s| {
            let ready = [0, 1].into_iter().all(|node| {
                s.runtime
                    .channel(node, &final_id)
                    .is_some_and(|st| st.state == ChannelState::ChannelReady)
            });
            Ok(ready.then_some(()))
        })?;
        self.runtime.note("Probe ManualAcceptDefaultTtl passed");
        Ok(())
    }

    /// Probe 4a: A channel that goes offline briefly after starting a peer-response wait
    /// (`ShutdownV2`), stays offline longer than `PEER_CHANNEL_RESPONSE_TIMEOUT`, reconnects into
    /// `Syncing`, and disconnects a second time before `ReestablishChannelV2` completes must NOT
    /// charge offline time to `paused_peer_response_wait_ms` or falsely force-close.
    fn probe_offline_syncing_disconnect_no_false_force_close(&mut self) -> Result<()> {
        let ch = self
            .open_between(0, 1, FUNDING_AMOUNT, 0, false, OpeningFault::None)?
            .channel;

        let bh_shutdown = Fault::BlackholePeer {
            from: 0,
            to: 1,
            matcher: FrameMatcher::channel(FrameKindFilter::ShutdownV2, ch),
        }
        .inject(&mut self.runtime)?;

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
        self.reply("Node 0 initiates cooperative shutdown", shutdown_reply)?;

        self.until(
            "Node 0 enters ShuttingDown with live peer response timer",
            |s| {
                let shutting_down = s
                    .runtime
                    .channel(0, &ch)
                    .is_some_and(|st| matches!(st.state, ChannelState::ShuttingDown(_)));
                Ok((shutting_down && bh_shutdown.hit(&s.runtime)).then_some(()))
            },
        )?;

        // Disconnect 1 while online wait is tiny (< 100ms), then spend > PEER_CHANNEL_RESPONSE_TIMEOUT
        // completely OFFLINE.
        let part1 = Fault::Partition {
            from: 0,
            to: 1,
            one_way: false,
        }
        .inject(&mut self.runtime)?;
        let _ = Fault::Disconnect(0, 1).inject(&mut self.runtime)?;
        self.until("Node 0 observes offline disconnect #1", |s| {
            Ok(s.runtime
                .channel(0, &ch)
                .is_some_and(|st| st.connectivity_state == ChannelConnectivityState::Offline)
                .then_some(()))
        })?;
        self.advance_clock_by(PEER_CHANNEL_RESPONSE_TIMEOUT + 5_000);

        // Hold ReestablishChannelV2 from 1->0 so reconnect stalls in Syncing, then disconnect #2
        // while Node 0 is still in Syncing.
        let bh_reest = Fault::BlackholePeer {
            from: 1,
            to: 0,
            matcher: FrameMatcher::channel(FrameKindFilter::ReestablishChannelV2, ch),
        }
        .inject(&mut self.runtime)?;
        part1.heal(&mut self.runtime);
        self.until("Node 0 enters Syncing on reconnect", |s| {
            Ok(s.runtime
                .channel(0, &ch)
                .is_some_and(|st| st.connectivity_state == ChannelConnectivityState::Syncing)
                .then_some(()))
        })?;
        let part2 = Fault::Partition {
            from: 0,
            to: 1,
            one_way: false,
        }
        .inject(&mut self.runtime)?;
        let _ = Fault::Disconnect(0, 1).inject(&mut self.runtime)?;
        self.until("Node 0 observes disconnect #2 during Syncing", |s| {
            Ok(s.runtime
                .channel(0, &ch)
                .is_some_and(|st| st.connectivity_state == ChannelConnectivityState::Offline)
                .then_some(()))
        })?;

        // Heal ReestablishChannelV2 and partition #2 so handshake finishes, while keeping
        // ShutdownV2 delayed briefly (< 200ms). If disconnect #2 charged the 35s offline period
        // into `paused_peer_response_wait_ms`, the resumed timer will immediately false-force-close
        // the channel even though actual online wait was < 200ms!
        bh_reest.heal(&mut self.runtime);
        part2.heal(&mut self.runtime);
        self.until(
            "Node 0 finishes reestablish handshake after disconnect #2",
            |s| {
                Ok(s.runtime
                    .channel(0, &ch)
                    .is_some_and(|st| st.connectivity_state == ChannelConnectivityState::Online)
                    .then_some(()))
            },
        )?;
        for _ in 0..20 {
            self.step()?;
        }

        let st0 = self
            .runtime
            .channel(0, &ch)
            .context("missing Node 0 channel after reconnect")?;
        ensure!(
            matches!(st0.state, ChannelState::ShuttingDown(_))
                && !st0
                    .session
                    .closing
                    .as_ref()
                    .is_some_and(|c| c.superseded_by_force_close),
            "Node 0 falsely escalated channel {} to force-close ({:?}, superseded={:?}) after offline Syncing disconnect",
            ch,
            st0.state,
            st0.session
                .closing
                .as_ref()
                .map(|c| c.superseded_by_force_close)
        );
        bh_shutdown.heal(&mut self.runtime);
        self.runtime
            .note("Probe OfflineSyncingDisconnectNoFalseForceClose passed");
        Ok(())
    }

    /// Probe 4b: When a peer hangs `RevokeAndAckV2`, disconnects after 60% of
    /// `PEER_CHANNEL_RESPONSE_TIMEOUT`, reconnects (triggering re-signing of the SAME
    /// unacknowledged commitment number), and hangs another 50%, Node 0 must force-close at the
    /// original cumulative deadline rather than resetting the clock on re-sign.
    fn probe_same_number_resign_preserves_deadline(&mut self) -> Result<()> {
        self.start_all_watchtowers(2)?;
        let ch = self
            .open_between(0, 1, FUNDING_AMOUNT, 0, false, OpeningFault::None)?
            .channel;
        let funding = self
            .runtime
            .channel(0, &ch)
            .context("missing opener channel")?
            .get_funding_transaction_outpoint()
            .context("missing funding outpoint")?;

        // Blackhole CommitmentSignedV2 from 0->1 so Node 1 never receives Node 0's commitment #1.
        // On reconnect, Node 1 advertises next_local_commitment_number == 1, forcing Node 0 to
        // re-sign the SAME unacknowledged commitment number via `stage_outgoing_v2`.
        let bh_cs = Fault::BlackholePeer {
            from: 0,
            to: 1,
            matcher: FrameMatcher::channel(FrameKindFilter::CommitmentSignedV2, ch),
        }
        .inject(&mut self.runtime)?;

        let pre = Hash256::from([0xE5; 32]);
        let hash: Hash256 = HashAlgorithm::CkbHash.hash(pre).into();
        let amount = 500 * 100_000_000;
        let inv = self.create_public_hold_invoice(1, amount, hash)?;
        self.send_direct_routed_payment(0, 1, funding, inv, amount, hash)?;

        self.until("Node 0 waiting_ack on initial commitment", |s| {
            let waiting = s
                .runtime
                .channel(0, &ch)
                .is_some_and(|st| st.tlc_state.waiting_ack);
            Ok((waiting && bh_cs.hit(&s.runtime)).then_some(()))
        })?;

        // Burn 60% of PEER_CHANNEL_RESPONSE_TIMEOUT online, then disconnect & reconnect so Node 0
        // re-signs the SAME commitment number while CommitmentSignedV2 stays blackholed.
        self.advance_clock_by((PEER_CHANNEL_RESPONSE_TIMEOUT * 6) / 10);
        let part = Fault::Partition {
            from: 0,
            to: 1,
            one_way: false,
        }
        .inject(&mut self.runtime)?;
        let _ = Fault::Disconnect(0, 1).inject(&mut self.runtime)?;
        self.until("Node 0 disconnects before re-sign", |s| {
            Ok(s.runtime
                .channel(0, &ch)
                .is_some_and(|st| st.connectivity_state == ChannelConnectivityState::Offline)
                .then_some(()))
        })?;
        part.heal(&mut self.runtime);
        self.until("Node 0 reconnects and re-signs same commitment", |s| {
            Ok(s.runtime
                .channel(0, &ch)
                .is_some_and(|st| {
                    st.connectivity_state == ChannelConnectivityState::Online
                        && st.tlc_state.waiting_ack
                })
                .then_some(()))
        })?;

        // Burn another 50% (cumulative 110% > 100%, but only 50% since re-sign).
        self.advance_clock_by((PEER_CHANNEL_RESPONSE_TIMEOUT * 5) / 10);
        self.notify_channel_event(
            0,
            ch,
            fnn::fiber::channel::ChannelEvent::MaintainChannelTlcs,
        )?;
        self.until(
            "Node 0 autonomously force-closes ch at original cumulative deadline",
            |s| {
                Ok(s.runtime
                    .channel(0, &ch)
                    .is_some_and(|st| {
                        matches!(
                            st.state,
                            ChannelState::Closed(flags)
                                if flags.contains(CloseFlags::UNCOOPERATIVE_LOCAL)
                        )
                    })
                    .then_some(()))
            },
        )?;
        bh_cs.heal(&mut self.runtime);
        let commit_tx = self.until("ch force-close tx confirmed on Node 0", |s| {
            Ok(s.runtime.channel(0, &ch).and_then(|st| {
                matches!(st.state, ChannelState::Closed(_))
                    .then(|| st.shutdown_transaction_hash.clone().map(Hash256::from))
                    .flatten()
            }))
        })?;
        let max_expiry = self
            .runtime
            .channel(0, &ch)
            .and_then(|st| st.tlc_state.all_tlcs().map(|t| t.expiry).max())
            .unwrap_or_else(|| self.clock_ms());
        self.advance_clock_past(max_expiry);
        self.until(
            "ch finishes on-chain settlement on both nodes after deadline force-close",
            |s| {
                if s.runtime.elapsed().as_millis().is_multiple_of(50) {
                    s.scan_onchain([0, 1])?;
                }
                let chain_settled = s.runtime.chain.commitment_settled(commit_tx);
                let both_final = [0, 1].into_iter().all(|node| {
                    s.runtime
                        .channel(node, &ch)
                        .is_some_and(|st| st.is_closed() && !st.is_waiting_onchain_settlement())
                });
                let pay_final = s
                    .runtime
                    .payment_status(0, hash)
                    .is_some_and(|st| st.is_final());
                Ok((chain_settled && both_final && pay_final).then_some(()))
            },
        )?;
        self.runtime
            .note("Probe SameNumberResignPreservesDeadline passed");
        Ok(())
    }

    /// Probe 5: After a hosted LSP tenant channel with a TLC force-closes, settles on-chain, and
    /// finalizes (deleting `shutdown_settlement_record` while retaining the settled TLC), the LSP
    /// must recognize the tenant as idle and allow `EvictTenant` to succeed.
    fn probe_finalized_force_close_hosted_tenant_idle(&mut self) -> Result<()> {
        let lsp_node = self.runtime.lsp_node.context("missing LSP node")?;
        self.start_lsp_watchtower()?;
        self.start_all_watchtowers(2)?;
        let public_edge = self.public_edge(0, lsp_node, FUNDING_AMOUNT, 0)?;
        self.wait_trampoline_ready(0, lsp_node)?;
        self.wait_wallet_online(0)?;

        let tenant_id = self.wallet_call(0, |reply| WalletCommand::Register { reply })?;
        let ch_ok = self.wallet_call(0, |reply| WalletCommand::OpenChannel {
            funding_amount: TENANT_FUNDING_AMOUNT,
            reply,
        })?;
        self.wait_tenant_channel_online(&tenant_id, ch_ok)?;

        // Send a hosted hold payment so ch_ok has a committed TLC, then force-close and settle on
        // chain so finalization deletes `shutdown_settlement_record` while retaining the settled
        // TLC record in `tlc_state`.
        let pre = Hash256::from([0xE6; 32]);
        let pay_hash: Hash256 = HashAlgorithm::CkbHash.hash(pre).into();
        let amount = 500 * 100_000_000;
        let inv = self.wallet_call(0, |reply| WalletCommand::CreateHoldInvoice {
            amount,
            payment_hash: pay_hash,
            preimage: pre,
            reply,
        })?;
        let _sent = self.pay(
            0,
            SendPaymentCommand {
                invoice: Some(inv.invoice_address),
                ..Default::default()
            },
        )?;
        self.until("hosted channel ch_ok commits hold TLC on tenant", |s| {
            let received = s
                .wallet_invoice_status_from_store(&tenant_id, pay_hash)
                .unwrap_or(None)
                == Some(CkbInvoiceStatus::Received);
            let tenant_idle = s
                .tenant_channel_state(&tenant_id, ch_ok)?
                .is_some_and(|st| {
                    !st.signing_context.is_awaiting_signature() && !st.tlc_state.waiting_ack
                });
            Ok((received && tenant_idle).then_some(()))
        })?;

        // Force-close from LSP side and settle on chain.
        let close_reply = self.runtime.request(lsp_node, |reply| {
            FiberActorCommand::ControlFiberChannel(ChannelCommandWithId {
                channel_id: ch_ok,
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
        self.reply("LSP force-closes ch_ok", close_reply)?;
        let commit_tx = self.until("ch_ok force-close tx confirmed on LSP", |s| {
            Ok(s.runtime.channel(lsp_node, &ch_ok).and_then(|st| {
                matches!(st.state, ChannelState::Closed(_))
                    .then(|| st.shutdown_transaction_hash.clone().map(Hash256::from))
                    .flatten()
            }))
        })?;
        let max_expiry = self
            .runtime
            .channel(lsp_node, &ch_ok)
            .and_then(|st| st.tlc_state.all_tlcs().map(|t| t.expiry).max())
            .unwrap_or_else(|| self.clock_ms());
        self.advance_clock_past(max_expiry);

        let tenant_ctx = self
            .lsp_call(|reply| LspServiceMessage::GetTenantRpcContext(tenant_id.clone(), reply))?;
        self.until(
            "ch_ok finishes on-chain settlement and finalizes on both LSP and tenant",
            |s| {
                if s.runtime.elapsed().as_millis().is_multiple_of(50) {
                    s.scan_onchain([lsp_node])?;
                    tenant_ctx.check_channels();
                    tenant_ctx.check_channels_shutdown();
                }
                let chain_settled = s.runtime.chain.commitment_settled(commit_tx);
                let lsp_done = s
                    .runtime
                    .channel(lsp_node, &ch_ok)
                    .is_some_and(|st| st.is_closed() && !st.is_waiting_onchain_settlement());
                let tenant_done = s
                    .tenant_channel_state(&tenant_id, ch_ok)?
                    .is_some_and(|st| st.is_closed() && !st.is_waiting_onchain_settlement());
                let pay_final = s
                    .runtime
                    .payment_status(0, pay_hash)
                    .is_some_and(|st| st.is_final());
                let deliveries_final = s.lsp_deliveries_final(lsp_node, &[pay_hash])?;
                Ok(
                    (chain_settled && lsp_done && tenant_done && pay_final && deliveries_final)
                        .then_some(()),
                )
            },
        )?;
        let _ = public_edge;

        // Now that ch_ok is finalized (shutdown_settlement_record deleted, settled TLC retained),
        // evicting the idle hosted tenant MUST succeed!
        let evict_res = self.exhaustion_lsp_call_raw(|reply| {
            LspServiceMessage::EvictTenant(tenant_id.clone(), reply)
        })?;
        ensure!(
            evict_res.is_ok(),
            "Hosted tenant {} could not be evicted after force-close finalization: {:?}",
            tenant_id,
            evict_res
        );
        HostedTenantIdleOracle::assert_tenant_evicted(&mut self.runtime, &tenant_id)?;
        self.runtime
            .note("Probe FinalizedForceCloseHostedTenantIdle passed");
        Ok(())
    }
}
