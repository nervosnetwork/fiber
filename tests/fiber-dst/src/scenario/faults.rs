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
pub(super) use chaos::Chaos;
pub(crate) use chaos::FaultProfile;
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
    /// Exercise the selected closing cut once the payment wave has drained.
    pub(super) fn run_wave_closing_cut(&mut self) -> Result<()> {
        let Some(point) = self.chaos.as_ref().and_then(Chaos::closing_cut) else {
            return Ok(());
        };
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
        if force {
            self.start_watchtowers([closer, peer])?;
            self.drain_external_watchtowers()?;
            self.advance_clock_past(self.clock_ms());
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
        let ckb_fault = Fault::Chain {
            node: opener,
            request: None,
            fault: ChainFault::Offline,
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
        self.until(
            "opening cut FundingAbortDeletedBeforeWatchtowerNotify hit",
            |s| Ok(injection.hit(&s.runtime).then_some(())),
        )?;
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
}
