use std::time::Duration;

use crate::chain_fault::{ChainEndpoint, ChainFault};
use crate::sqlite_vfs::DiskFault;
use anyhow::{anyhow, ensure, Context, Result};
use fnn::fiber::channel::{
    ChannelActorMessage, ChannelActorStateStore, ChannelCommand, ChannelCommandWithId,
    ShutdownCommand,
};
use fnn::fiber::{ChannelState, FiberActorCommand, Hash256, PaymentStatus};
use fnn::fiber_types::CloseFlags;
use ractor::ActorRef;
use rand::{rngs::StdRng, Rng, SeedableRng};
use tokio::sync::oneshot;

use crate::host::{FrameDelay, TcpFault, NAMES};

use super::{funding::OpeningFault, receive, Driver, FUNDING_AMOUNT, TICK};

mod chaos;
mod injection;
mod window;

#[cfg(test)]
pub(super) use chaos::metadata_batch_write;
pub(super) use chaos::{Chaos, FaultCategory, PostExpiryBurstKind};
pub use chaos::{with_fault_profile_override, FaultProfile};
pub(super) use injection::{Fault, Injection, MailboxTarget, ProtocolPoint};
pub(super) use window::{schedule_fault_windows, FaultWindow};

pub(super) fn long_delay_rng(seed: u64) -> Option<StdRng> {
    let mut rng = StdRng::seed_from_u64(seed ^ 0x6465_6c61_792d_6473);
    rng.random_ratio(1, 3).then_some(rng)
}

pub(super) fn sample_long_delay(rng: &mut StdRng, after: usize) -> FrameDelay {
    FrameDelay {
        after,
        duration: TICK * rng.random_range(1_000..=2_000),
    }
}

impl Driver {
    /// Exercise the selected closing cuts once the payment wave has drained.
    pub(super) fn run_wave_closing_cut(&mut self) -> Result<()> {
        let points = self
            .chaos
            .as_ref()
            .map(Chaos::closing_cuts)
            .unwrap_or_default();
        if points.is_empty() {
            return Ok(());
        }
        for point in points {
            self.run_single_wave_closing_cut(point)?;
        }
        Ok(())
    }

    fn run_single_wave_closing_cut(&mut self, point: ProtocolPoint) -> Result<()> {
        self.drain_external_watchtowers()?;
        if let Some(violation) = self
            .runtime
            .trace
            .borrow()
            .iter()
            .find(|line| line.contains("ORACLE VIOLATION: external watchtower accepted"))
        {
            return Err(anyhow!("{violation}"));
        }
        let Some((closer, peer)) = self.runtime.links.keys().copied().find(|&(a, b)| {
            a < b
                && self.runtime.lsp_node != Some(a)
                && self.runtime.lsp_node != Some(b)
                && self.runtime.link(a, b)
                && self.runtime.node_available(a)
                && self.runtime.node_available(b)
        }) else {
            return Ok(());
        };
        // Use a private channel so the cut composes with the wave's recovered nodes without
        // removing a route that later payment probes require.
        let chaos = self.chaos.take();
        let edge = self.open_between(closer, peer, FUNDING_AMOUNT, 0, false, OpeningFault::None);
        self.chaos = chaos;
        let channel = edge?.channel;
        if matches!(point, ProtocolPoint::WatchtowerTxSent) {
            let commitment = self.confirm_force_close(channel, closer, peer)?;
            return self.run_wave_watchtower_cut(closer, peer, channel, commitment);
        }
        let force = matches!(point, ProtocolPoint::ForceCloseBroadcastBeforePersist);
        let state = self
            .runtime
            .channel(closer, &channel)
            .context("closing cut channel")?;
        ensure!(
            self.runtime.channel_online(closer, peer, &channel)
                && state.is_ready()
                && !state.any_tlc_pending(),
            "closing cut requires a ready channel without pending TLCs"
        );
        let funding = state
            .get_funding_transaction_outpoint()
            .context("closing cut funding")?;
        let key = format!("pause:{point:?}");
        let preceding_hits = self.coverage.hit_count(&key);
        let expires = self.runtime.elapsed() + Duration::from_secs(3);
        self.chaos
            .as_mut()
            .context("closing cut requires chaos")?
            .arm_extra_cut(
                &mut self.runtime,
                &self.coverage,
                closer,
                channel,
                point,
                0,
                expires,
            )?;
        let mut reply = self.runtime.request(closer, |reply| {
            FiberActorCommand::ControlFiberChannel(ChannelCommandWithId {
                channel_id: channel,
                command: ChannelCommand::Shutdown(
                    ShutdownCommand {
                        close_script: None,
                        fee_rate: None,
                        force,
                    },
                    reply,
                ),
            })
        })?;
        self.until("closing cut reached", |s| {
            if let Ok(Err(error)) = reply.try_recv() {
                return Err(anyhow!(error).context("closing cut shutdown request"));
            }
            ensure!(
                s.runtime.elapsed() <= expires,
                "closing cut missed {point:?}"
            );
            Ok((s.coverage.hit_count(&key) > preceding_hits).then_some(()))
        })?;
        self.until("closing cut node restarts", |s| {
            Ok(s.runtime.node_available(closer).then_some(()))
        })?;
        let tx = self.until("closing cut transaction confirmed on both endpoints", |s| {
            if s.runtime.elapsed().as_millis().is_multiple_of(50) {
                for node in [closer, peer] {
                    s.runtime.request(node, |reply| {
                        FiberActorCommand::CheckChannelShutdown(channel, reply)
                    })?;
                }
            }
            let Some(tx) = s.runtime.chain.confirmed_spend(&funding) else {
                return Ok(None);
            };
            let closed = [(closer, CloseFlags::UNCOOPERATIVE_LOCAL), (peer, CloseFlags::UNCOOPERATIVE_REMOTE)]
                .into_iter().all(|(node, force_flag)| {
                    s.runtime.channel(node, &channel).is_some_and(|state| {
                        matches!(state.state, ChannelState::Closed(flags)
                            if flags.contains(if force { force_flag } else { CloseFlags::COOPERATIVE }))
                            && state.shutdown_transaction_hash.clone().map(Hash256::from) == Some(tx)
                    })
                });
            Ok(closed.then_some(tx))
        })
        .with_context(|| {
            let spend = self.runtime.chain.confirmed_spend(&funding);
            let states = [closer, peer].map(|node| {
                self.runtime.channel(node, &channel).map(|state| state.state)
            });
            format!("{point:?} channel={channel} confirmed_spend={spend:?} endpoint_states={states:?}")
        })?;
        if matches!(
            point,
            ProtocolPoint::CoopCloseBroadcastBeforePersist
                | ProtocolPoint::ForceCloseBroadcastBeforePersist
        ) {
            // Overlap a closing-tx chain reorg + remine right after `closer` restarts so both
            // endpoints reconcile across a close-tx reorg rather than a sanitized single confirm.
            if self.runtime.chain.reorg_committed_tx(tx) {
                for _ in 0..3 {
                    self.step()?;
                }
                self.advance_clock_by(10_000);
                let _ = self.runtime.chain.propose_staged_tx(tx);
                let _ = self.runtime.chain.commit_staged_tx(tx);
                let _ = self.scan_onchain([closer, peer]);
                self.coverage.hit("closing_cut_reorg_overlapped");
            }
        }
        if force {
            self.start_watchtowers([closer, peer])?;
            self.drain_external_watchtowers()?;
            let wt_lag = Fault::WatchtowerChain {
                node: closer,
                request: None,
                fault: ChainFault::IndexerLag(2),
            }
            .inject(&mut self.runtime)?;
            self.advance_clock_past(self.clock_ms());
            for _ in 0..3 {
                self.step()?;
            }
            wt_lag.heal(&mut self.runtime);
            self.finish_onchain_close([closer, peer], channel, tx)?;
        }
        crate::oracle::ChannelCloseNotificationOracle::audit(&self.runtime)?;
        Ok(())
    }

    /// Deterministically exercise one of the two opening/abort `ProtocolPoint` boundaries
    /// (`ChannelIdRewritten` on ~25% of seeds, `FundingAbortDeletedBeforeWatchtowerNotify` on ~25%
    /// of seeds) in random swarm mode.
    pub(super) fn run_wave_opening_cut(&mut self, seed: u64) -> Result<()> {
        let mode = super::domain_rng(seed, b"opencutp").random_range(0..4);
        if mode >= 2 {
            return Ok(());
        }
        let Some((opener, acceptor)) = self
            .runtime
            .links
            .keys()
            .copied()
            .find(|&(a, b)| {
                a < b
                    && self.runtime.lsp_node != Some(a)
                    && self.runtime.lsp_node != Some(b)
                    && self.runtime.link(a, b)
                    && self.runtime.node_available(a)
                    && self.runtime.node_available(b)
            })
            .or_else(|| {
                self.runtime.links.keys().copied().find(|&(a, b)| {
                    a < b
                        && self.runtime.link(a, b)
                        && self.runtime.node_available(a)
                        && self.runtime.node_available(b)
                })
            })
        else {
            return Ok(());
        };
        if mode == 0 {
            let temporary = self.begin_open(opener, acceptor, FUNDING_AMOUNT / 4, 0, false)?;
            self.coverage.arm("pause:ChannelIdRewritten");
            let injection = Fault::ProtocolPause {
                node: opener,
                channel: temporary,
                point: ProtocolPoint::ChannelIdRewritten,
                preceding_hits: 0,
            }
            .inject(&mut self.runtime)?;
            let reply = self.accept_open(acceptor, temporary, FUNDING_AMOUNT / 4)?;
            let response = self.reply("opening cut accept channel for ID rewrite", reply)?;
            let channel = response.new_channel_id;
            ensure!(response.old_channel_id == temporary && temporary != channel);
            self.until("opening cut ChannelIdRewritten hit", |s| {
                Ok(injection.hit(&s.runtime).then_some(()))
            })?;
            self.coverage.hit("pause:ChannelIdRewritten");
            self.coverage.record_fired("pause:ChannelIdRewritten", 1);
            self.runtime.crash(opener);
            injection.heal(&mut self.runtime);
            self.step()?;
            self.runtime.restart(opener);
            let online = self
                .until("opening cut ChannelIdRewritten reconciles", |s| {
                    if !s.runtime.node_available(opener) {
                        return Ok(None);
                    }
                    if s.runtime.channel_online(opener, acceptor, &channel) {
                        return Ok(Some(true));
                    }
                    let both_absent = s.runtime.link(opener, acceptor)
                        && s.runtime.funding_record_absent(opener, temporary)?
                        && s.runtime.funding_record_absent(opener, channel)?
                        && s.runtime.funding_record_absent(acceptor, channel)?;
                    Ok(both_absent.then_some(false))
                })
                .with_context(|| {
                    format!("opening cut ChannelIdRewritten {temporary} -> {channel}")
                })?;
            self.until(
                "opening cut ChannelIdRewritten channels reestablished",
                |s| {
                    let stuck = s
                        .runtime
                        .store(opener)?
                        .get_all_channel_states()
                        .into_iter()
                        .any(|st| {
                            matches!(st.state, ChannelState::ChannelReady)
                                && st.reestablishing
                                && s.runtime.peers.contains(&st.remote_pubkey)
                        });
                    Ok((!stuck).then_some(()))
                },
            )?;
            self.drain_external_watchtowers()?;
            crate::oracle::OpeningRecordOracle::audit(&self.runtime)?;
            crate::oracle::ConsistencyOracle::audit(&self.runtime, &[], &[])?;
            self.runtime.note(format_args!(
                "opening cut ChannelIdRewritten recovered {}->{} temp={temporary} channel={channel} online={online}",
                NAMES[opener], NAMES[acceptor]
            ));
            return Ok(());
        }

        let temporary = self.begin_open(opener, acceptor, FUNDING_AMOUNT / 10, 0, false)?;
        // Fail opener's `Fund` request after a short delay so `accept_open` returns
        // `new_channel_id` and `ProtocolPause` is armed on `acceptor` before `TxAbort` arrives.
        let ckb_fault = Fault::Chain {
            node: opener,
            request: None,
            fault: ChainFault::Timeout(Duration::from_millis(20)),
        }
        .inject(&mut self.runtime)?;
        let reply = self.accept_open(acceptor, temporary, FUNDING_AMOUNT / 10)?;
        let response = self.reply("opening cut accept channel for funding abort", reply)?;
        let channel = response.new_channel_id;
        ensure!(response.old_channel_id == temporary && temporary != channel);
        self.coverage
            .arm("pause:FundingAbortDeletedBeforeWatchtowerNotify");
        let injection = Fault::ProtocolPause {
            node: acceptor,
            channel,
            point: ProtocolPoint::FundingAbortDeletedBeforeWatchtowerNotify,
            preceding_hits: 0,
        }
        .inject(&mut self.runtime)?;
        let deadline = self.runtime.elapsed() + Duration::from_secs(45);
        while !injection.hit(&self.runtime) {
            ensure!(
                self.runtime.elapsed() < deadline,
                "timed out waiting for opening cut FundingAbortDeletedBeforeWatchtowerNotify hit"
            );
            self.step()?;
        }
        self.coverage
            .hit("pause:FundingAbortDeletedBeforeWatchtowerNotify");
        self.coverage
            .record_fired("pause:FundingAbortDeletedBeforeWatchtowerNotify", 1);
        self.runtime.crash(acceptor);
        injection.heal(&mut self.runtime);
        ckb_fault.heal(&mut self.runtime);
        self.step()?;
        self.runtime.restart(acceptor);
        self.until(
            "opening cut FundingAbortDeletedBeforeWatchtowerNotify reconciles",
            |s| {
                if !s.runtime.node_available(acceptor) {
                    return Ok(None);
                }
                let both_absent = s.runtime.link(opener, acceptor)
                    && s.runtime.funding_record_absent(opener, temporary)?
                    && s.runtime.funding_record_absent(opener, channel)?
                    && s.runtime.funding_record_absent(acceptor, channel)?;
                Ok(both_absent.then_some(()))
            },
        )
        .with_context(|| {
            format!(
                "opening cut FundingAbortDeletedBeforeWatchtowerNotify {temporary} -> {channel}"
            )
        })?;
        self.until(
            "opening cut FundingAbortDeletedBeforeWatchtowerNotify channels reestablished",
            |s| {
                let stuck = s
                    .runtime
                    .store(acceptor)?
                    .get_all_channel_states()
                    .into_iter()
                    .any(|st| {
                        matches!(st.state, ChannelState::ChannelReady)
                            && st.reestablishing
                            && s.runtime.peers.contains(&st.remote_pubkey)
                    });
                Ok((!stuck).then_some(()))
            },
        )?;
        self.drain_external_watchtowers()?;
        crate::oracle::WatchtowerWatchSetOracle::audit(&self.runtime)?;
        crate::oracle::OpeningRecordOracle::audit(&self.runtime)?;
        self.runtime.note(format_args!(
            "opening cut FundingAbortDeletedBeforeWatchtowerNotify recovered {}->{} channel={channel}",
            NAMES[opener], NAMES[acceptor]
        ));
        Ok(())
    }

    fn run_wave_watchtower_cut(
        &mut self,
        closer: usize,
        peer: usize,
        channel: Hash256,
        commitment: Hash256,
    ) -> Result<()> {
        self.start_watchtowers([closer, peer])?;
        self.drain_external_watchtowers()?;
        let tower = self.server_tower(closer)?;
        let store = tower.store.borrow();
        ensure!(
            store.as_ref().is_some_and(|store| {
                self.watchtower_matches_commitment_for_node(store, closer, &channel, commitment)
            }) && !self.runtime.chain.commitment_settled(commitment),
            "watchtower cut requires a watched, unsettled commitment"
        );
        drop(store);
        let point = ProtocolPoint::WatchtowerTxSent;
        let key = format!("pause:{point:?}");
        let preceding_hits = self.coverage.hit_count(&key);
        self.advance_clock_past(self.clock_ms());
        let expires = self.runtime.elapsed() + Duration::from_secs(3);
        self.chaos
            .as_mut()
            .context("watchtower cut requires chaos")?
            .arm_extra_cut(
                &mut self.runtime,
                &self.coverage,
                closer,
                channel,
                point,
                0,
                expires,
            )?;
        self.until("watchtower cut reached", |s| {
            if s.coverage.hit_count(&key) > preceding_hits {
                return Ok(Some(()));
            }
            ensure!(
                s.runtime.elapsed() <= expires,
                "watchtower cut missed {channel}"
            );
            if s.runtime.elapsed().as_millis().is_multiple_of(50) {
                s.watchtower_check(closer)?;
            }
            Ok(None)
        })?;
        self.finish_onchain_close([closer, peer], channel, commitment)?;
        self.start_watchtowers([closer, peer])?;
        Ok(())
    }

    pub(super) fn faults(&mut self) -> Result<()> {
        let channel = self
            .open_between(0, 1, FUNDING_AMOUNT, 0, false, OpeningFault::CkbOutage)?
            .channel;
        self.ckb_fault_payment(
            &channel,
            0,
            1,
            100,
            ChainFault::Timeout(Duration::from_millis(30)),
        )?;
        for fault in [
            DiskFault::WriteIo,
            DiskFault::TornWrite,
            DiskFault::DiskFull,
            DiskFault::SyncIo,
            DiskFault::Locked,
        ] {
            self.disk_fault_payment(&channel, 0, 100, fault)?;
        }
        // Transient SQLITE_BUSY is absorbed transparently by SQLite's busy handler without crash.
        {
            let before = self.balances(&channel)?;
            let busy = Fault::Sqlite {
                node: 1,
                fault: DiskFault::Busy,
                batch: None,
            }
            .inject(&mut self.runtime)?;
            let payment = self.start_payment(0, 100)?;
            self.until("transient SQLite Busy hits node B without crashing", |s| {
                Ok(busy.hit(&s.runtime).then_some(()))
            })?;
            ensure!(
                !self.runtime.nodes.borrow()[1].storage_failed,
                "transient SQLite Busy unexpectedly crashed node B"
            );
            ensure!(
                self.runtime.node_available(1),
                "transient SQLite Busy must leave node B available without manual disk.clear()"
            );
            busy.heal(&mut self.runtime);
            let status = self.finish_payment(&channel, 0, payment, 100, before)?;
            ensure!(
                status == PaymentStatus::Success,
                "payment did not settle after transient SQLite Busy"
            );
            self.runtime
                .note("B absorbed transient SQLite Busy via busy handler without crash");
        }
        // Verify hard power-loss WAL truncation BEFORE dropping SQLite connection (suppressing
        // graceful close-checkpoint) leaves a synchronous=FULL node completely intact.
        let (wal_existed, pre_dirty) = self.runtime.disks[1]
            .begin_power_loss()
            .map_err(|e| anyhow!(e))?;
        ensure!(
            wal_existed,
            "expected live WAL file on node B before power-loss crash"
        );
        ensure!(
            pre_dirty == 0,
            "expected 0 unsynced bytes under synchronous=FULL, found {pre_dirty}"
        );
        self.runtime.crash(1);
        let (_, discarded) = self.runtime.disks[1]
            .complete_power_loss()
            .map_err(|e| anyhow!(e))?;
        ensure!(
            discarded == 0,
            "synchronous=FULL power-loss must discard 0 committed bytes, got {discarded}"
        );
        self.runtime.note(format_args!(
            "B power-loss WAL rollback wal_existed={wal_existed} discarded={discarded} bytes under synchronous=FULL"
        ));
        self.runtime.restart(1);
        self.wait_online(0, 1, &channel)?;
        for fault in [
            TcpFault::Dial,
            TcpFault::Read,
            TcpFault::Write,
            TcpFault::MidFrameEof,
        ] {
            self.tcp_fault_payment(&channel, 0, 100, fault)?;
        }
        // Stress partial TCP framing reassembly (13-byte writes) + natural idle keepalive timeout.
        self.runtime.links[&(0, 1)].set_chunk_size(Some(13));
        self.runtime.links[&(1, 0)].set_chunk_size(Some(13));
        self.probe(&channel)?;
        self.runtime.links[&(0, 1)].set_chunk_size(None);
        self.runtime.links[&(1, 0)].set_chunk_size(None);
        self.runtime.note("chunked TCP framing reassembly verified");

        let idle_before = self.runtime.links[&(1, 0)].idle_disconnects();
        self.runtime.links[&(1, 0)].set_idle_timeout(Some(Duration::from_millis(80)));
        self.until("link idle keepalive timeout disconnects quiet peer", |s| {
            Ok((s.runtime.links[&(1, 0)].idle_disconnects() > idle_before).then_some(()))
        })?;
        self.runtime.links[&(1, 0)].set_idle_timeout(None);
        self.wait_online(0, 1, &channel)?;
        self.runtime
            .note("TCP idle keepalive disconnect and reconnect verified");

        self.queue_fault_payment(&channel, 0, 100)?;
        self.mailbox_fault_payment(&channel, 0, 1, 100, Duration::from_millis(50))?;
        self.long_frame_delay_payment(&channel)?;
        self.probe(&channel)
    }

    fn long_frame_delay_payment(&mut self, channel: &Hash256) -> Result<()> {
        let delay = Duration::from_secs(7);
        let before = self.balances(channel)?;
        let started = self.runtime.elapsed();
        let injection = Fault::DelayPeerFrame {
            from: 0,
            to: 1,
            rule: FrameDelay {
                after: 0,
                duration: delay,
            },
        }
        .inject(&mut self.runtime)?;
        let payment = self.start_payment(0, 100)?;
        self.until(
            "the payment is still pending before the delayed frame can arrive",
            |s| {
                ensure!(s.runtime.link(0, 1), "frame delay disconnected the peers");
                ensure!(
                    s.runtime
                        .payment_status(0, payment)
                        .is_some_and(|status| !status.is_final()),
                    "payment terminated before the delayed frame could arrive"
                );
                s.check_safety(channel, before, 0, 100)?;
                Ok((injection.hit(&s.runtime)
                    && s.runtime.elapsed() - started >= delay - Duration::from_millis(10))
                .then_some(()))
            },
        )?;
        self.runtime.note(format_args!(
            "long peer frame delay kept payment {payment} pending"
        ));
        injection.heal(&mut self.runtime);
        let status = self.finish_payment(channel, 0, payment, 100, before)?;
        ensure!(
            status == PaymentStatus::Success && self.runtime.elapsed() - started >= delay,
            "payment did not settle after the long peer frame delay"
        );
        Ok(())
    }

    pub(super) fn begin_ckb_funding_fault(&mut self, node: usize) -> Result<Injection> {
        self.runtime
            .note(format_args!("{} CKB offline during funding", NAMES[node]));
        Fault::Chain {
            node,
            request: None,
            fault: ChainFault::Offline,
        }
        .inject(&mut self.runtime)
    }

    pub(super) fn restore_ckb_funding(
        &mut self,
        node: usize,
        channel: &Hash256,
        outage: Injection,
    ) -> Result<()> {
        self.until("CKB outage blocks a funding command", |s| {
            Ok(outage
                .chain_hit(&s.runtime, Some(ChainEndpoint::Actor))
                .then_some(()))
        })?;
        ensure!(
            self.runtime
                .channel(node, channel)
                .is_none_or(|state| state.state != ChannelState::ChannelReady),
            "funding completed while CKB was unavailable"
        );
        outage.heal(&mut self.runtime);
        let slowdown = Fault::Chain {
            node,
            request: Some((ChainEndpoint::Client, "get_block_timestamp")),
            fault: ChainFault::Slow(Duration::from_millis(30)),
        }
        .inject(&mut self.runtime)?;
        self.until("funding reaches the delayed block timestamp query", |s| {
            Ok(slowdown.hit(&s.runtime).then_some(()))
        })?;
        slowdown.heal(&mut self.runtime);
        Ok(())
    }

    pub(super) fn ckb_fault_payment(
        &mut self,
        channel: &Hash256,
        from: usize,
        target: usize,
        amount: u128,
        fault: ChainFault,
    ) -> Result<()> {
        let before = self.balances(channel)?;
        let injection = Fault::Chain {
            node: target,
            request: Some((ChainEndpoint::Client, "get_shutdown_tx")),
            fault,
        }
        .inject(&mut self.runtime)?;
        let payment = self.start_payment(from, amount)?;
        let check = self.runtime.request(target, |reply| {
            FiberActorCommand::CheckChannelShutdown(*channel, reply)
        })?;
        self.reply("request CKB shutdown query", check)?;
        self.until(
            "active channel's chain query hits the scheduled fault",
            |s| {
                s.check_safety(channel, before, from, amount)?;
                Ok(injection.hit(&s.runtime).then_some(()))
            },
        )?;
        injection.heal(&mut self.runtime);
        self.finish_payment(channel, from, payment, amount, before)?;
        for node in [0, 1] {
            let store = self.runtime.store(node)?;
            fnn::simulation::verify_payment_hash_index(&store).map_err(|error| anyhow!(error))?;
        }
        Ok(())
    }

    pub(super) fn disk_fault_payment(
        &mut self,
        channel: &Hash256,
        from: usize,
        amount: u128,
        fault: DiskFault,
    ) -> Result<()> {
        let target = 1 - from;
        let before = self.balances(channel)?;
        let injection = Fault::Sqlite {
            node: target,
            fault,
            batch: None,
        }
        .inject(&mut self.runtime)?;
        self.runtime
            .note(format_args!("{} arm SQLite {fault:?}", NAMES[target]));
        let payment = self.start_payment(from, amount)?;
        self.until("SQLite error stops the target node", |s| {
            s.check_safety(channel, before, from, amount)?;
            Ok(s.runtime.nodes.borrow()[target]
                .storage_failed
                .then_some(()))
        })?;
        ensure!(injection.hit(&self.runtime), "SQLite hit a different fault");
        ensure!(
            self.runtime.payment_status(from, payment) != Some(PaymentStatus::Success),
            "payer observed success before the failed write recovered"
        );
        injection.heal(&mut self.runtime);
        self.finish_payment(channel, from, payment, amount, before)?;
        for node in [0, 1] {
            let store = self.runtime.store(node)?;
            fnn::simulation::verify_payment_hash_index(&store).map_err(|error| anyhow!(error))?;
        }
        Ok(())
    }

    pub(super) fn tcp_fault_payment(
        &mut self,
        channel: &Hash256,
        from: usize,
        amount: u128,
        fault: TcpFault,
    ) -> Result<()> {
        let target = match fault {
            TcpFault::Dial => 0,
            TcpFault::Read => 1 - from,
            TcpFault::Write | TcpFault::MidFrameEof => from,
        };
        let injection = Fault::Tcp {
            from: target,
            to: 1 - target,
            fault,
            reconnect: fault == TcpFault::Dial,
        }
        .inject(&mut self.runtime)?;
        self.runtime
            .note(format_args!("{} arm TCP {fault:?}", NAMES[target]));
        if fault == TcpFault::Dial {
            self.until("TCP dial fault", |s| {
                Ok(injection.hit(&s.runtime).then_some(()))
            })?;
            self.wait_online(0, 1, channel)?;
        }
        let before = self.balances(channel)?;
        let payment = self.start_payment(from, amount)?;
        self.until("TCP operation hits the scheduled fault", |s| {
            s.check_safety(channel, before, from, amount)?;
            Ok(injection.hit(&s.runtime).then_some(()))
        })?;
        self.runtime
            .note(format_args!("{} hit TCP {fault:?}", NAMES[target]));
        injection.heal(&mut self.runtime);
        self.finish_payment(channel, from, payment, amount, before)?;
        for node in [0, 1] {
            let store = self.runtime.store(node)?;
            fnn::simulation::verify_payment_hash_index(&store).map_err(|error| anyhow!(error))?;
        }
        Ok(())
    }

    pub(super) fn queue_fault_payment(
        &mut self,
        channel: &Hash256,
        from: usize,
        amount: u128,
    ) -> Result<()> {
        let before = self.balances(channel)?;
        let injection = Fault::Writer { from, to: 1 - from }.inject(&mut self.runtime)?;
        let payment = self.start_payment(from, amount)?;
        self.until("bounded TCP writer queue applies backpressure", |s| {
            s.check_safety(channel, before, from, amount)?;
            Ok(injection.hit(&s.runtime).then_some(()))
        })?;
        self.runtime.note(format_args!(
            "{} bounded TCP writer queue full",
            NAMES[from]
        ));
        injection.heal(&mut self.runtime);
        self.finish_payment(channel, from, payment, amount, before)?;
        for node in [0, 1] {
            let store = self.runtime.store(node)?;
            fnn::simulation::verify_payment_hash_index(&store).map_err(|error| anyhow!(error))?;
        }
        Ok(())
    }

    fn channel_actor(
        &mut self,
        node: usize,
        channel: Hash256,
    ) -> Result<ActorRef<ChannelActorMessage>> {
        let mut receiver = self.runtime.request(node, |reply| {
            FiberActorCommand::GetChannelActor(channel, reply)
        })?;
        self.until("live channel actor", |_| receive(&mut receiver))?
            .context("channel actor is missing")
    }

    pub(super) fn mailbox_fault_payment(
        &mut self,
        channel: &Hash256,
        from: usize,
        target: usize,
        amount: u128,
        delay: Duration,
    ) -> Result<()> {
        const BURST: usize = 4;
        let slow = self.channel_actor(target, *channel)?;
        let healthy = self.channel_actor(1 - target, *channel)?;
        let before = self.balances(channel)?;
        let started = self.runtime.elapsed();
        let fault = Fault::Mailbox {
            target: MailboxTarget::Actor(slow.get_cell()),
            delay,
        }
        .inject(&mut self.runtime)?;
        self.runtime.note(format_args!(
            "{} slow channel mailbox {channel} by {delay:?} per message",
            NAMES[target]
        ));

        let request_status = |actor: &ActorRef<ChannelActorMessage>| {
            let (reply, receiver) = oneshot::channel();
            actor
                .send_message(ChannelActorMessage::Command(ChannelCommand::TestBarrier(
                    reply.into(),
                )))
                .map_err(|error| anyhow!(error.to_string()))?;
            Ok::<_, anyhow::Error>(receiver)
        };
        let mut backlog = (0..BURST)
            .map(|_| request_status(&slow))
            .collect::<Result<Vec<_>>>()?;
        let mut control = request_status(&healthy)?;
        let network_control = self
            .runtime
            .request(target, FiberActorCommand::GetInflightPaymentCount)?;
        self.reply("unaffected network on the same node", network_control)?;
        self.until("unaffected channel handles its request", |_| {
            receive(&mut control)
        })?;
        ensure!(
            self.runtime.elapsed() - started < delay,
            "mailbox delay stalled an untargeted actor"
        );
        ensure!(
            backlog
                .iter_mut()
                .all(|reply| matches!(reply.try_recv(), Err(oneshot::error::TryRecvError::Empty))),
            "target mailbox answered before the first delay elapsed"
        );
        self.runtime.note(format_args!(
            "{} channel mailbox backlog={BURST} pending replies; local network and {} channel responded",
            NAMES[target],
            NAMES[1 - target]
        ));
        for (index, reply) in backlog.iter_mut().enumerate() {
            self.until("slow channel handles its queued request", |_| {
                receive(reply)
            })?;
            ensure!(
                self.runtime.elapsed() - started >= delay * (index as u32 + 1),
                "mailbox backlog drained faster than one message per {delay:?}"
            );
        }
        let backlog_hits = fault.mailbox_hits();
        ensure!(
            backlog_hits >= BURST as u64,
            "mailbox delay missed the burst"
        );

        let payment = self.start_payment(from, amount)?;
        ensure!(
            self.finish_payment(channel, from, payment, amount, before)? == PaymentStatus::Success,
            "payment did not settle through the slow actor"
        );
        let payment_hits = fault.mailbox_hits() - backlog_hits;
        ensure!(
            payment_hits > 0,
            "payment did not exercise the slow mailbox"
        );
        fault.heal(&mut self.runtime);
        self.runtime.note(format_args!(
            "{} channel mailbox recovered after {payment_hits} further delayed messages",
            NAMES[target]
        ));
        Ok(())
    }

    /// Seeded funding-confirmation 1-2 block reorg probe for `random --chaos`:
    /// runs on ~45% of seeds (~75% under `ChainReorgStress`).
    ///
    /// Opens a fresh public channel (`funding_tx` confirmed at height `H`), rolls `funding_tx`
    /// back to `Pending` via `reorg_committed_tx`, mines 2-3 empty fork blocks while scanning
    /// on-chain (optionally restarting one endpoint on 50% of seeds), re-confirms `funding_tx`
    /// at `H_new > H`, completes a live payment across the reorged channel, audits consistency,
    /// and cleanly closes the temporary channel.
    pub(super) fn run_seeded_funding_reorg_probe(&mut self, seed: u64) -> Result<()> {
        use ckb_types::core::tx_pool::TxStatus;
        use fnn::fiber_types::HashAlgorithm;
        use fnn::invoice::{CkbInvoiceStatus, Currency, InvoiceBuilder, InvoiceStore};
        use rand::seq::IndexedRandom;

        let mut rng = super::domain_rng(seed, b"fundreog");
        let trigger_prob = if FaultProfile::from_seed(seed) == FaultProfile::ChainReorgStress {
            0.75
        } else {
            0.45
        };
        if !rng.random_bool(trigger_prob) {
            return Ok(());
        }

        let n_peers = self.runtime.peers.len();
        let mut pairs = Vec::new();
        for u in 0..n_peers {
            if self.runtime.lsp_node == Some(u) || !self.runtime.node_available(u) {
                continue;
            }
            for v in 0..n_peers {
                if u != v
                    && self.runtime.lsp_node != Some(v)
                    && self.runtime.node_available(v)
                    && self.runtime.link(u, v)
                {
                    pairs.push((u, v));
                }
            }
        }
        let Some(&(a, b)) = pairs.choose(&mut rng) else {
            return Ok(());
        };

        // ~35% of triggers exercise unconfirmed funding-tx abandonment (simulating permanent
        // eviction / double-spend before confirmation) and verify clean dual-endpoint teardown.
        if rng.random_bool(0.35) {
            return self.run_funding_unconfirmed_abandon_variant(a, b);
        }

        let edge = self.public_edge(a, b, FUNDING_AMOUNT, 0)?;
        let channel = edge.channel;
        let funding_tx_hash = edge.funding_tx;
        let funding_outpoint = self
            .runtime
            .channel(a, &channel)
            .context("funding reorg missing channel state on opener")?
            .get_funding_transaction_outpoint()
            .context("funding reorg missing funding outpoint")?;
        let initial_height = match self.runtime.chain.tx_status(funding_tx_hash) {
            Some(TxStatus::Committed(h, ..)) => h,
            other => {
                return Err(anyhow!(
                    "funding reorg expected Committed funding tx {funding_tx_hash}, got {other:?}"
                ));
            }
        };
        ensure!(
            self.runtime.channel_online(a, b, &channel),
            "funding reorg expected channel {channel} online after open"
        );

        // Roll funding_tx back to Pending (1-2 block shallow reorg).
        ensure!(
            self.runtime.chain.reorg_committed_tx(funding_tx_hash),
            "funding reorg failed to roll back committed funding tx {funding_tx_hash}"
        );
        ensure!(
            matches!(
                self.runtime.chain.tx_status(funding_tx_hash),
                Some(TxStatus::Pending)
            ),
            "funding reorg expected Pending status for {funding_tx_hash}"
        );
        ensure!(
            self.runtime.chain.cell_output(&funding_outpoint).is_none()
                && self.runtime.chain.live_cell(&funding_outpoint).is_none(),
            "funding outpoint {funding_outpoint} must not be confirmed during reorg"
        );

        let fork_blocks: usize = rng.random_range(2..=3);
        let restart_victim = rng
            .random_bool(0.5)
            .then(|| if rng.random() { a } else { b });
        self.runtime.note(format_args!(
            "funding-reorg probe {}->{} channel={channel} funding_tx={funding_tx_hash} H={initial_height} fork_blocks={fork_blocks} restart={:?}",
            NAMES[a],
            NAMES[b],
            restart_victim.map(|n| NAMES[n])
        ));

        for block_idx in 0..fork_blocks {
            self.advance_clock_by(5);
            self.scan_onchain([a, b])?;
            self.step()?;
            if block_idx == 0 {
                if let Some(victim) = restart_victim {
                    self.runtime.crash(victim);
                    self.step()?;
                    self.runtime.restart(victim);
                    self.until("funding reorg restarted endpoint available", |s| {
                        Ok(s.runtime.node_available(victim).then_some(()))
                    })?;
                }
            }
        }

        // Re-confirm funding_tx at H_new > H.
        self.runtime
            .chain
            .commit_staged_tx(funding_tx_hash)
            .map_err(|e| anyhow!("funding reorg recommit {funding_tx_hash}: {e}"))?;
        let new_height = match self.runtime.chain.tx_status(funding_tx_hash) {
            Some(TxStatus::Committed(h, ..)) => h,
            other => {
                return Err(anyhow!(
                    "funding reorg expected Committed after recommit {funding_tx_hash}, got {other:?}"
                ));
            }
        };
        ensure!(
            new_height > initial_height,
            "funding reorg expected H_new ({new_height}) > H ({initial_height})"
        );
        ensure!(
            self.runtime.chain.live_cell(&funding_outpoint).is_some(),
            "funding outpoint {funding_outpoint} must be live after recommit"
        );

        self.until("funding reorg channel ready on both endpoints", |s| {
            if s.runtime.elapsed().as_millis().is_multiple_of(50) {
                s.scan_onchain([a, b])?;
            }
            let ready = s.runtime.channel_online(a, b, &channel)
                && [a, b].into_iter().all(|node| {
                    s.runtime
                        .channel(node, &channel)
                        .is_some_and(|st| st.is_ready() && !st.reestablishing)
                });
            Ok(ready.then_some(()))
        })?;

        // Complete a live payment across the reorged channel.
        let preimage = Hash256::from(rng.random::<[u8; 32]>());
        let payment_hash: Hash256 = HashAlgorithm::CkbHash.hash(preimage).into();
        let a_bal_before = self
            .runtime
            .channel(a, &channel)
            .context("funding reorg missing channel on a before payment")?
            .get_local_balance();
        let b_bal_before = self
            .runtime
            .channel(b, &channel)
            .context("funding reorg missing channel on b before payment")?
            .get_local_balance();
        let amount = (100 * 100_000_000).min(a_bal_before / 2);
        ensure!(amount > 0, "funding reorg requires positive payment amount");

        let payee_key = fnn::fiber::Privkey::from([(b + 1) as u8; 32]);
        let invoice = InvoiceBuilder::new(Currency::Fibd)
            .amount(Some(amount))
            .payment_hash(payment_hash)
            .payee_pub_key(self.runtime.peers[b].into())
            .build_with_sign(|msg| {
                secp256k1::SECP256K1.sign_ecdsa_recoverable(msg, &payee_key.0)
            })?;
        let invoice_str = invoice.to_string();
        let mut inv_reply = self.runtime.request(b, |reply| {
            FiberActorCommand::AddInvoice(invoice, Some(preimage), reply)
        })?;
        self.until("funding reorg invoice added", |_| {
            receive(&mut inv_reply)?.transpose().map_err(Into::into)
        })?;
        self.send_direct_routed_payment(
            a,
            b,
            funding_outpoint.clone(),
            invoice_str,
            amount,
            payment_hash,
        )?;
        self.until("funding reorg live payment settles", |s| {
            let paid = s.runtime.payment_status(a, payment_hash) == Some(PaymentStatus::Success)
                && s.runtime.store(b)?.get_invoice_status(&payment_hash)
                    == Some(CkbInvoiceStatus::Paid);
            let settled = [a, b].into_iter().all(|node| {
                s.runtime
                    .channel(node, &channel)
                    .is_some_and(|st| !st.any_tlc_pending() && !st.tlc_state.waiting_ack)
            });
            Ok((paid && settled).then_some(()))
        })?;

        let a_bal_after = self
            .runtime
            .channel(a, &channel)
            .context("funding reorg missing channel on a after payment")?
            .get_local_balance();
        let b_bal_after = self
            .runtime
            .channel(b, &channel)
            .context("funding reorg missing channel on b after payment")?
            .get_local_balance();
        ensure!(
            a_bal_after == a_bal_before - amount && b_bal_after == b_bal_before + amount,
            "funding reorg balance mismatch: a {a_bal_before}->{a_bal_after}, b {b_bal_before}->{b_bal_after}, amount={amount}"
        );
        crate::oracle::ConsistencyOracle::audit(&self.runtime, &[], &[])?;

        // Cleanly close the temporary channel so no dangling state remains.
        let close_reply = self.runtime.request(a, |reply| {
            FiberActorCommand::ControlFiberChannel(ChannelCommandWithId {
                channel_id: channel,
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
        self.reply("funding reorg cooperative close", close_reply)?;
        self.until(
            "funding reorg temporary channel closed on both endpoints",
            |s| {
                if s.runtime.elapsed().as_millis().is_multiple_of(50) {
                    s.scan_onchain([a, b])?;
                }
                let closed = s.runtime.chain.confirmed_spend(&funding_outpoint).is_some()
                    && [a, b].into_iter().all(|node| {
                        s.runtime
                            .channel(node, &channel)
                            .is_some_and(|st| matches!(st.state, ChannelState::Closed(_)))
                    });
                Ok(closed.then_some(()))
            },
        )?;
        if restart_victim.is_some() {
            self.wait_all_ready_channels_reestablished(
                "funding reorg post-restart channels reestablished",
            )?;
        }
        crate::oracle::ConsistencyOracle::audit(&self.runtime, &[], &[])?;
        self.coverage.hit("chaos_funding_confirm_reorg");
        self.runtime.note(format_args!(
            "funding-reorg probe passed channel={channel} H={initial_height}->H_new={new_height}"
        ));
        Ok(())
    }

    fn run_funding_unconfirmed_abandon_variant(&mut self, a: usize, b: usize) -> Result<()> {
        struct SendTxOfflineGuard {
            a_access: crate::chain_fault::SimulatedChainAccess,
            b_access: crate::chain_fault::SimulatedChainAccess,
        }
        impl Drop for SendTxOfflineGuard {
            fn drop(&mut self) {
                self.a_access.set_for(
                    crate::chain_fault::ChainEndpoint::Actor,
                    "SendTx",
                    ChainFault::Healthy,
                );
                self.b_access.set_for(
                    crate::chain_fault::ChainEndpoint::Actor,
                    "SendTx",
                    ChainFault::Healthy,
                );
            }
        }
        self.runtime.chain_access[a].set_for(
            crate::chain_fault::ChainEndpoint::Actor,
            "SendTx",
            ChainFault::Offline,
        );
        self.runtime.chain_access[b].set_for(
            crate::chain_fault::ChainEndpoint::Actor,
            "SendTx",
            ChainFault::Offline,
        );
        let send_tx_guard = SendTxOfflineGuard {
            a_access: self.runtime.chain_access[a].clone(),
            b_access: self.runtime.chain_access[b].clone(),
        };

        let temporary = self.begin_open(a, b, FUNDING_AMOUNT / 10, 0, false)?;
        let reply = self.accept_open(b, temporary, FUNDING_AMOUNT / 10)?;
        let response = self.reply("funding unconfirmed abandon accept channel", reply)?;
        let channel = response.new_channel_id;
        ensure!(response.old_channel_id == temporary && temporary != channel);

        // Wait until opener has built and signed the funding tx while `SendTx` is held offline.
        let funding_tx_hash = self.until("funding unconfirmed signed tx ready", |s| {
            let Some(st) = s.runtime.channel(a, &channel) else {
                return Ok(None);
            };
            if st.is_ready() || st.funding_tx_confirmed_at.is_some() {
                return Ok(None);
            }
            let Some(funding_tx) = st
                .funding_tx
                .as_ref()
                .map(|tx| ckb_types::prelude::IntoTransactionView::into_view(tx.clone()))
            else {
                return Ok(None);
            };
            Ok(Some(Hash256::from(funding_tx.hash())))
        })?;
        ensure!(
            self.runtime.chain.tx_status(funding_tx_hash).is_none(),
            "funding unconfirmed abandon expected unconfirmed funding tx {funding_tx_hash}"
        );

        // Abandon the unconfirmed channel on opener (as after permanent mempool eviction /
        // funding input double-spend) and verify both endpoints clean up with zero zombie state.
        let abandon_reply = self
            .runtime
            .request(a, |reply| FiberActorCommand::AbandonChannel(channel, reply))?;
        self.reply("funding unconfirmed abandon channel", abandon_reply)?;
        self.until(
            "funding unconfirmed channel aborted cleanly on opener",
            |s| {
                let aborted = s.runtime.funding_record_absent(a, temporary)?
                    && s.runtime.funding_record_absent(a, channel)?;
                Ok(aborted.then_some(()))
            },
        )?;
        if !self.runtime.funding_record_absent(b, channel)? {
            let abandon_b = self
                .runtime
                .request(b, |reply| FiberActorCommand::AbandonChannel(channel, reply))?;
            let _ = self.reply("funding unconfirmed abandon channel on peer", abandon_b);
        }
        self.until(
            "funding unconfirmed channel aborted cleanly on both endpoints",
            |s| {
                let aborted = s.runtime.funding_record_absent(a, temporary)?
                    && s.runtime.funding_record_absent(a, channel)?
                    && s.runtime.funding_record_absent(b, channel)?;
                Ok(aborted.then_some(()))
            },
        )?;
        drop(send_tx_guard);
        ensure!(
            self.runtime.chain.tx_status(funding_tx_hash).is_none(),
            "abandoned unconfirmed funding tx {funding_tx_hash} must not be confirmed"
        );
        self.drain_external_watchtowers()?;
        crate::oracle::OpeningRecordOracle::audit(&self.runtime)?;
        crate::oracle::WatchtowerWatchSetOracle::audit(&self.runtime)?;
        crate::oracle::ConsistencyOracle::audit(&self.runtime, &[], &[])?;
        self.coverage.hit("chaos_funding_unconfirmed_abandon");
        self.runtime.note(format_args!(
            "funding-unconfirmed-abandon probe passed {}->{} channel={channel} tx={funding_tx_hash}",
            NAMES[a], NAMES[b]
        ));
        Ok(())
    }

    /// Seeded external-funding input double-spend probe for `random --chaos` (commit `f9cfacaf97`
    /// #1747): opens an externally-funded channel (`OpenChannelWithExternalFunding` +
    /// `SubmitSignedFundingTx`) consuming a live `Secp256k1Lock` UTXO, holds confirmation via
    /// `ChainFault`, verifies `AbandonChannel` is rejected while the funding input is unspent,
    /// spends the funding input in a conflicting transaction via
    /// `SimulatedChain::spend_outpoint_conflict`, and asserts clean dual-endpoint teardown via
    /// `OpeningRecordOracle`, `WatchtowerWatchSetOracle`, and `ConsistencyOracle`.
    pub(super) fn run_seeded_external_funding_input_spent_probe(
        &mut self,
        seed: u64,
    ) -> Result<()> {
        use std::collections::BTreeSet;

        use ckb_types::core::{Capacity, TransactionBuilder};
        use ckb_types::packed::{Bytes, CellOutput, OutPoint};
        use ckb_types::prelude::{Builder, Entity, IntoTransactionView, Pack};
        use fnn::ckb::contracts::{get_cell_deps_sync, Contract};
        use fnn::fiber::network::OpenChannelWithExternalFundingCommand;
        use fnn::fiber::Privkey;
        use rand::seq::IndexedRandom;

        struct ExternalFundingProbeGuard {
            a_access: crate::chain_fault::SimulatedChainAccess,
            b_access: crate::chain_fault::SimulatedChainAccess,
        }
        impl Drop for ExternalFundingProbeGuard {
            fn drop(&mut self) {
                self.a_access.set_external_funding_input(None);
                self.a_access
                    .set_for(ChainEndpoint::Actor, "SendTx", ChainFault::Healthy);
                self.b_access
                    .set_for(ChainEndpoint::Actor, "SendTx", ChainFault::Healthy);
            }
        }

        let mut rng = super::domain_rng(seed, b"extfndsp");
        let n_peers = self.runtime.peers.len();
        let mut pairs = Vec::new();
        for u in 0..n_peers {
            if self.runtime.lsp_node == Some(u) || !self.runtime.node_available(u) {
                continue;
            }
            for v in 0..n_peers {
                if u != v
                    && self.runtime.lsp_node != Some(v)
                    && self.runtime.node_available(v)
                    && self.runtime.link(u, v)
                {
                    pairs.push((u, v));
                }
            }
        }
        if pairs.is_empty() {
            for u in 0..n_peers {
                if !self.runtime.node_available(u) {
                    continue;
                }
                for v in 0..n_peers {
                    if u != v && self.runtime.node_available(v) && self.runtime.link(u, v) {
                        pairs.push((u, v));
                    }
                }
            }
        }
        let &(a, b) = pairs
            .choose(&mut rng)
            .context("external funding input-spent probe requires a connected peer pair")?;

        let mut ext_key_bytes = [0u8; 32];
        rng.fill(&mut ext_key_bytes);
        if ext_key_bytes.iter().all(|&byte| byte == 0) {
            ext_key_bytes[0] = 0x42;
        }
        let ext_key = Privkey::from(ext_key_bytes);
        let wallet_lock = crate::chain::SimulatedChain::wallet_lock_script(ext_key.clone());
        let secp_deps = get_cell_deps_sync(vec![Contract::Secp256k1Lock], &None)
            .context("external funding probe secp256k1 cell deps")?;

        let funding_amount = FUNDING_AMOUNT / 10;
        let seed_capacity =
            u64::try_from(funding_amount * 2).context("external funding seed capacity overflow")?;
        let seed_tx = TransactionBuilder::default()
            .output(
                CellOutput::new_builder()
                    .capacity(Capacity::shannons(seed_capacity).pack())
                    .lock(wallet_lock.clone())
                    .build(),
            )
            .output_data(Bytes::default())
            .build();
        let seed_tx_hash = self.runtime.chain.mint_genesis_tx(seed_tx);
        let wallet_outpoint = OutPoint::new(seed_tx_hash.into(), 0);
        ensure!(
            self.runtime.chain.live_cell(&wallet_outpoint).is_some(),
            "external funding seed cell {wallet_outpoint} must be live on chain"
        );

        let guard = ExternalFundingProbeGuard {
            a_access: self.runtime.chain_access[a].clone(),
            b_access: self.runtime.chain_access[b].clone(),
        };
        self.runtime.chain_access[a]
            .set_external_funding_input(Some((wallet_outpoint.clone(), secp_deps.clone())));

        let existing_pending: BTreeSet<Hash256> = self.runtime.nodes.borrow()[b]
            .pending_channels
            .iter()
            .copied()
            .collect();
        let open_reply = self.runtime.request(a, |reply| {
            FiberActorCommand::OpenChannelWithExternalFunding(
                OpenChannelWithExternalFundingCommand {
                    pubkey: self.runtime.peers[b],
                    funding_amount,
                    public: false,
                    shutdown_script: wallet_lock.clone(),
                    funding_lock_script: wallet_lock.clone(),
                    funding_lock_script_cell_deps: secp_deps.into_iter().collect(),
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
                reply,
            )
        })?;

        let temp_id = self.until("external funding probe pending offer on acceptor", |s| {
            Ok(s.runtime.nodes.borrow()[b]
                .pending_channels
                .iter()
                .copied()
                .find(|id| !existing_pending.contains(id)))
        })?;
        let accept_reply = self.accept_open(b, temp_id, funding_amount)?;
        let accept_resp = self.reply("external funding probe accept channel", accept_reply)?;
        let channel = accept_resp.new_channel_id;
        ensure!(accept_resp.old_channel_id == temp_id && temp_id != channel);

        let open_resp = self.reply("external funding probe open channel", open_reply)?;
        let unsigned_tx = open_resp.unsigned_funding_tx;
        ensure!(
            unsigned_tx.clone().into_view().input_pts_iter().next()
                == Some(wallet_outpoint.clone()),
            "unsigned external funding tx did not consume injected input {wallet_outpoint}"
        );

        let signed_tx = self
            .runtime
            .chain
            .sign_secp256k1_tx(unsigned_tx.into_view(), &ext_key)?
            .data();

        // Hold funding transaction broadcast offline on both endpoints so the signed external
        // funding tx remains unconfirmed on chain.
        self.runtime.chain_access[a].set_for(ChainEndpoint::Actor, "SendTx", ChainFault::Offline);
        self.runtime.chain_access[b].set_for(ChainEndpoint::Actor, "SendTx", ChainFault::Offline);

        let submit_reply =
            self.runtime
                .request(a, |reply| FiberActorCommand::SubmitSignedFundingTx {
                    channel_id: open_resp.channel_id,
                    signed_tx: signed_tx.clone(),
                    reply,
                })?;
        let funding_tx_hash = self.reply("external funding submit signed tx", submit_reply)?;
        ensure!(
            self.runtime.chain.tx_status(funding_tx_hash).is_none(),
            "external funding tx {funding_tx_hash} unexpectedly confirmed while SendTx was offline"
        );
        ensure!(
            self.runtime
                .channel(a, &channel)
                .is_some_and(|st| st.ephemeral_config.external_funding.signed_submitted),
            "opener channel {channel} did not persist signed_submitted=true"
        );

        // While the funding input is still live, manual AbandonChannel must be rejected.
        let mut abandon_reply = self
            .runtime
            .request(a, |reply| FiberActorCommand::AbandonChannel(channel, reply))?;
        let abandon_res = self.until(
            "external funding abandon rejected while input unspent",
            |_| receive(&mut abandon_reply),
        )?;
        ensure!(
            abandon_res.is_err(),
            "AbandonChannel must be rejected after submit_signed_funding_tx while funding input is unspent"
        );
        ensure!(
            self.runtime.channel(a, &channel).is_some(),
            "rejected AbandonChannel unexpectedly deleted external funding channel {channel}"
        );

        // Spend the watched funding input in a conflicting confirmed transaction.
        let mut payout_key_bytes = [0x99u8; 32];
        payout_key_bytes[0] = (a + 1) as u8;
        let payout_lock =
            crate::chain::SimulatedChain::wallet_lock_script(Privkey::from(payout_key_bytes));
        let conflict_tx_hash = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .context("helper runtime for spend_outpoint_conflict")?
            .block_on(self.runtime.chain.spend_outpoint_conflict(
                wallet_outpoint.clone(),
                ext_key,
                payout_lock,
            ))?;
        ensure!(
            self.runtime.chain.confirmed_spend(&wallet_outpoint) == Some(conflict_tx_hash),
            "conflicting tx {conflict_tx_hash} did not consume watched input {wallet_outpoint}"
        );

        // Verify both endpoints automatically tear down the stuck unconfirmed channel.
        self.until(
            "external funding channel aborted cleanly on both endpoints after input spend",
            |s| {
                let aborted = s.runtime.funding_record_absent(a, temp_id)?
                    && s.runtime.funding_record_absent(a, channel)?
                    && s.runtime.funding_record_absent(b, channel)?;
                Ok(aborted.then_some(()))
            },
        )?;
        drop(guard);
        ensure!(
            self.runtime.chain.tx_status(funding_tx_hash).is_none(),
            "aborted external funding tx {funding_tx_hash} must not be confirmed"
        );

        self.drain_external_watchtowers()?;
        crate::oracle::OpeningRecordOracle::audit(&self.runtime)?;
        crate::oracle::WatchtowerWatchSetOracle::audit(&self.runtime)?;
        crate::oracle::ConsistencyOracle::audit(&self.runtime, &[], &[])?;
        self.coverage.hit("chaos_external_funding_input_spent");
        self.runtime.note(format_args!(
            "external-funding-input-spent probe passed {}->{} channel={channel} funding_tx={funding_tx_hash} conflict_tx={conflict_tx_hash}",
            NAMES[a], NAMES[b]
        ));
        Ok(())
    }

    /// Seeded mutual concurrent cooperative shutdown race probe with an active hold TLC:
    /// runs on ~50% of seeds.
    ///
    /// Opens a fresh public channel `(a, b)`, commits a live hold TLC on both endpoints,
    /// simultaneously enqueues cooperative `ShutdownChannel` commands to BOTH `a` and `b`,
    /// optionally injects a brief link disconnect or single-node restart (50%), resolves the
    /// hold TLC (50% settle / 50% cancel), confirms the closing tx on-chain, and strictly
    /// verifies terminal closed state, zero pending TLCs, payment/invoice outcome consistency,
    /// exact CKB balance conservation on-chain, and `ConsistencyOracle::audit`.
    pub(super) fn run_seeded_mutual_shutdown_race_probe(&mut self, seed: u64) -> Result<()> {
        use ckb_types::prelude::Unpack;
        use fnn::fiber_types::HashAlgorithm;
        use fnn::invoice::{CkbInvoiceStatus, InvoiceStore};
        use rand::seq::IndexedRandom;

        let mut rng = super::domain_rng(seed, b"mutshut0");
        if !rng.random_bool(0.5) {
            return Ok(());
        }

        let n_peers = self.runtime.peers.len();
        let mut pairs = Vec::new();
        for u in 0..n_peers {
            if self.runtime.lsp_node == Some(u) || !self.runtime.node_available(u) {
                continue;
            }
            for v in 0..n_peers {
                if u != v
                    && self.runtime.lsp_node != Some(v)
                    && self.runtime.node_available(v)
                    && self.runtime.link(u, v)
                {
                    pairs.push((u, v));
                }
            }
        }
        let Some(&(a, b)) = pairs.choose(&mut rng) else {
            return Ok(());
        };

        let edge = self.public_edge(a, b, FUNDING_AMOUNT, 0)?;
        let channel = edge.channel;
        let st_a = self
            .runtime
            .channel(a, &channel)
            .context("mutual shutdown missing channel on a")?;
        let st_b = self
            .runtime
            .channel(b, &channel)
            .context("mutual shutdown missing channel on b")?;
        let funding_outpoint = st_a
            .get_funding_transaction_outpoint()
            .context("mutual shutdown missing funding outpoint")?;
        let funding_cell_capacity: u64 = self
            .runtime
            .chain
            .cell_output(&funding_outpoint)
            .context("mutual shutdown missing funding cell")?
            .capacity()
            .unpack();
        let a_total_before = st_a.get_local_balance() + u128::from(st_a.local_reserved_ckb_amount);
        let b_total_before = st_b.get_local_balance() + u128::from(st_b.local_reserved_ckb_amount);
        ensure!(
            a_total_before + b_total_before == u128::from(funding_cell_capacity),
            "mutual shutdown funding capacity mismatch: a={a_total_before} b={b_total_before} cell={funding_cell_capacity}"
        );
        let lock_a = crate::chain::SimulatedChain::wallet_lock_script(fnn::fiber::Privkey::from(
            [(a + 1) as u8; 32],
        ));
        let lock_b = crate::chain::SimulatedChain::wallet_lock_script(fnn::fiber::Privkey::from(
            [(b + 1) as u8; 32],
        ));
        ensure!(
            lock_a != lock_b,
            "mutual shutdown requires distinct payout locks for endpoints"
        );
        let wallet_a_before = self.runtime.chain.lock_capacity(&lock_a);
        let wallet_b_before = self.runtime.chain.lock_capacity(&lock_b);

        let preimage = Hash256::from(rng.random::<[u8; 32]>());
        let payment_hash: Hash256 = HashAlgorithm::CkbHash.hash(preimage).into();
        let amount = (rng.random_range(100..=300) * 100_000_000).min(st_a.get_local_balance() / 2);
        ensure!(
            amount > 0,
            "mutual shutdown requires positive hold TLC amount"
        );
        let invoice = self.create_public_hold_invoice(b, amount, payment_hash)?;
        self.send_direct_routed_payment(
            a,
            b,
            funding_outpoint.clone(),
            invoice,
            amount,
            payment_hash,
        )?;

        self.until(
            "mutual shutdown hold TLC committed on both endpoints",
            |s| {
                let received = s.runtime.store(b)?.get_invoice_status(&payment_hash)
                    == Some(CkbInvoiceStatus::Received);
                let [sa, sb] = [a, b].map(|node| s.runtime.channel(node, &channel));
                let ready = sa.zip(sb).is_some_and(|(sa, sb)| {
                    !sa.tlc_state.waiting_ack
                        && !sb.tlc_state.waiting_ack
                        && sa
                            .tlc_state
                            .all_tlcs()
                            .any(|t| t.payment_hash == payment_hash)
                        && sb
                            .tlc_state
                            .all_tlcs()
                            .any(|t| t.payment_hash == payment_hash)
                });
                Ok((received && ready).then_some(()))
            },
        )?;

        // Simultaneously enqueue cooperative ShutdownChannel commands to BOTH endpoints before
        // driving either reply so both race ShutdownV2 frames while the hold TLC is active.
        let mut reply_a = self.runtime.request(a, |reply| {
            FiberActorCommand::ControlFiberChannel(ChannelCommandWithId {
                channel_id: channel,
                command: ChannelCommand::Shutdown(
                    ShutdownCommand {
                        close_script: Some(lock_a.clone()),
                        fee_rate: None,
                        force: false,
                    },
                    reply,
                ),
            })
        })?;
        let mut reply_b = self.runtime.request(b, |reply| {
            FiberActorCommand::ControlFiberChannel(ChannelCommandWithId {
                channel_id: channel,
                command: ChannelCommand::Shutdown(
                    ShutdownCommand {
                        close_script: Some(lock_b.clone()),
                        fee_rate: None,
                        force: false,
                    },
                    reply,
                ),
            })
        })?;
        let res_a = self.until("mutual shutdown reply a", |_| receive(&mut reply_a))?;
        let res_b = self.until("mutual shutdown reply b", |_| receive(&mut reply_b))?;
        ensure!(
            res_a.is_ok() && res_b.is_ok(),
            "mutual shutdown: expected both concurrent shutdown commands to succeed: a={res_a:?}, b={res_b:?}"
        );

        self.until("mutual shutdown both endpoints enter ShuttingDown", |s| {
            let shutting = [a, b].into_iter().all(|node| {
                s.runtime
                    .channel(node, &channel)
                    .is_some_and(|st| matches!(st.state, ChannelState::ShuttingDown(_)))
            });
            Ok(shutting.then_some(()))
        })?;

        let disrupt_mode = if rng.random_bool(0.5) {
            if rng.random_bool(0.5) {
                self.runtime.reset_link(a, b);
                self.step()?;
                self.until("mutual shutdown link reconnected", |s| {
                    Ok(s.runtime.link(a, b).then_some(()))
                })?;
                "reset_link"
            } else {
                let victim = if rng.random() { a } else { b };
                self.runtime.crash(victim);
                self.step()?;
                self.runtime.restart(victim);
                self.until(
                    "mutual shutdown restarted node available and reconnected",
                    |s| Ok((s.runtime.node_available(victim) && s.runtime.link(a, b)).then_some(())),
                )?;
                "restart"
            }
        } else {
            "none"
        };

        let settle_hold = rng.random_bool(0.5);
        self.runtime.note(format_args!(
            "mutual-shutdown-race probe {}<->{} channel={channel} amount={amount} disrupt={disrupt_mode} settle={settle_hold}",
            NAMES[a], NAMES[b]
        ));

        if settle_hold {
            let mut settle_reply = self.runtime.request(b, |reply| {
                FiberActorCommand::SettleInvoice(payment_hash, preimage, reply)
            })?;
            self.until("mutual shutdown SettleInvoice reply", |_| {
                receive(&mut settle_reply)?
                    .transpose()
                    .map_err(|e| anyhow!("{e:?}"))
            })?;
        } else {
            let mut cancel_reply = self.runtime.request(b, |reply| {
                FiberActorCommand::CancelInvoice(payment_hash, reply)
            })?;
            self.until("mutual shutdown CancelInvoice reply", |_| {
                receive(&mut cancel_reply)?
                    .transpose()
                    .map_err(|e| anyhow!("{e:?}"))
            })?;
        }

        let close_tx_hash = self.until(
            "mutual shutdown cooperative close confirmed on both endpoints",
            |s| {
                if s.runtime.elapsed().as_millis().is_multiple_of(50) {
                    s.scan_onchain([a, b])?;
                }
                let Some(tx_hash) = s.runtime.chain.confirmed_spend(&funding_outpoint) else {
                    return Ok(None);
                };
                let both_closed = [a, b].into_iter().all(|node| {
                    s.runtime.channel(node, &channel).is_some_and(|st| {
                        matches!(st.state, ChannelState::Closed(flags) if flags.contains(CloseFlags::COOPERATIVE))
                            && st.shutdown_transaction_hash.clone().map(Hash256::from) == Some(tx_hash)
                            && !st.any_tlc_pending()
                    })
                });
                Ok(both_closed.then_some(tx_hash))
            },
        )?;

        let expected_payment = if settle_hold {
            PaymentStatus::Success
        } else {
            PaymentStatus::Failed
        };
        let expected_invoice = if settle_hold {
            CkbInvoiceStatus::Paid
        } else {
            CkbInvoiceStatus::Cancelled
        };
        self.until(
            "mutual shutdown payment/invoice reach expected terminal status",
            |s| {
                let p_ok = s.runtime.payment_status(a, payment_hash) == Some(expected_payment);
                let i_ok =
                    s.runtime.store(b)?.get_invoice_status(&payment_hash) == Some(expected_invoice);
                Ok((p_ok && i_ok).then_some(()))
            },
        )?;

        // Exact CKB balance conservation on-chain.
        let close_tx = self
            .runtime
            .chain
            .confirmed_transaction(close_tx_hash)
            .context("mutual shutdown missing confirmed closing tx")?;
        let mut out_a: u128 = 0;
        let mut out_b: u128 = 0;
        let mut out_total: u128 = 0;
        for output in close_tx.outputs() {
            let cap = u128::from(Unpack::<u64>::unpack(&output.capacity()));
            out_total += cap;
            if output.lock() == lock_a {
                out_a += cap;
            } else if output.lock() == lock_b {
                out_b += cap;
            }
        }
        let funding_cap = u128::from(funding_cell_capacity);
        ensure!(
            out_total == out_a + out_b && out_total <= funding_cap,
            "mutual shutdown unexpected closing tx outputs: out_a={out_a} out_b={out_b} out_total={out_total} funding={funding_cap}"
        );
        let closing_fee = funding_cap - out_total;
        let (expected_a, expected_b) = if settle_hold {
            (a_total_before - amount, b_total_before + amount)
        } else {
            (a_total_before, b_total_before)
        };
        ensure!(
            out_a <= expected_a && out_b <= expected_b,
            "mutual shutdown payout exceeded expected: out=({out_a},{out_b}) expected=({expected_a},{expected_b})"
        );
        ensure!(
            (expected_a - out_a) + (expected_b - out_b) == closing_fee,
            "mutual shutdown CKB conservation failed: fee={closing_fee} deltas=({},{})",
            expected_a - out_a,
            expected_b - out_b
        );
        let wallet_a_after = self.runtime.chain.lock_capacity(&lock_a);
        let wallet_b_after = self.runtime.chain.lock_capacity(&lock_b);
        ensure!(
            wallet_a_after == wallet_a_before + out_a && wallet_b_after == wallet_b_before + out_b,
            "mutual shutdown on-chain wallet delta mismatch: a {wallet_a_before}->{wallet_a_after} (out {out_a}), b {wallet_b_before}->{wallet_b_after} (out {out_b})"
        );

        if disrupt_mode == "restart" {
            self.wait_all_ready_channels_reestablished(
                "mutual shutdown post-restart channels reestablished",
            )?;
        }
        crate::oracle::ConsistencyOracle::audit(&self.runtime, &[], &[])?;
        crate::oracle::ChannelCloseNotificationOracle::audit(&self.runtime)?;
        self.coverage.hit("chaos_mutual_shutdown_tlc_race");
        self.runtime.note(format_args!(
            "mutual-shutdown-race probe passed channel={channel} close_tx={close_tx_hash} fee={closing_fee} settle={settle_hold} disrupt={disrupt_mode}"
        ));
        Ok(())
    }

    pub(super) fn wait_all_ready_channels_reestablished(&mut self, label: &str) -> Result<()> {
        self.until(label, |s| {
            let stuck = (0..s.runtime.peers.len()).any(|node| {
                if !s.runtime.node_available(node) {
                    return false;
                }
                s.runtime
                    .store(node)
                    .map(|store| {
                        store.get_all_channel_states().into_iter().any(|st| {
                            matches!(st.state, ChannelState::ChannelReady)
                                && st.reestablishing
                                && s.runtime.peers.contains(&st.remote_pubkey)
                        })
                    })
                    .unwrap_or(false)
            });
            Ok((!stuck).then_some(()))
        })
    }
}
