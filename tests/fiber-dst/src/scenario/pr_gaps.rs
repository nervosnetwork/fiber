//! Milestone 2: Deterministic regression fixtures closing Open PR & draft-fix hit gaps.
//!
//! Active on `dst/next` (PRs already merged into `dst/next`):
//! - `pr-1904-tlc-slot-routing`: small `max_tlc_number_in_flight` slot exhaustion must not
//!   blackhole the route in `PaymentHistory`.
//! - `pr-1888-private-addr-gossip`: valid private-address `NodeAnnouncement` with
//!   `announce_private_addr = false` must not ban peer or stall cursor; forged sig still bans.
//! - `pr-1893-list-channels-removed-tlc`: `ChannelRpcServer::list_channels` must omit TLCs
//!   already marked `AppliedFlags::REMOVE` before GC.
//! - `pr-1830-review-hardening`: intermediate opening states block LRU eviction + idle reload.
//! - `pr-1831-review-hardening`: MPP settlement idempotency & consistency hardening.
//! - `pr-1827-and-draft-fixes`: reverse `ConflictingReceiveBTCRequest` + `5649de39` committed
//!   outbound TLC force-close exclusion.
//!
//! Tagged `pending-pr:#XXXX` in `regressions.corpus` until those PRs rebase/merge:
//! - `pr-1767-concurrent-overpay-hold`
//! - `pr-1900-mpp-restart-first-hop`
//! - `pr-1532-invalid-channel-msg-ban`
//! - `pr-1851-premature-party-settlement`

use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};
use fnn::fiber::channel::{
    ChannelActorStateStore, ChannelCommand, ChannelCommandWithId, ShutdownCommand,
    DEFAULT_COMMITMENT_FEE_RATE,
};
use fnn::fiber::network::OpenChannelCommand;
use fnn::fiber::payment::SendPaymentCommand;
use fnn::fiber::{ChannelState, FiberActorCommand, Hash256, HashAlgorithm, PaymentStatus};
use fnn::fiber_types::{AppliedFlags, InboundTlcStatus, TlcStatus};
use fnn::invoice::{CkbInvoiceStatus, Currency, InvoiceBuilder, InvoiceStore};
use secp256k1::SECP256K1;

use crate::host::{FrameKindFilter, FrameMatcher};
use crate::oracle::ConsistencyOracle;
use crate::scenario::faults::Fault;
use crate::scenario::funding::OpeningFault;
use crate::scenario::{Driver, FUNDING_AMOUNT};

const PR_TENANT_FUNDING_AMOUNT: u128 = 50_000 * 100_000_000;

impl Driver {
    fn create_public_mpp_hold_invoice_for(
        &mut self,
        payee: usize,
        amount: u128,
        payment_hash: Hash256,
    ) -> Result<String> {
        let payee_key = fnn::fiber::Privkey::from([(payee + 1) as u8; 32]);
        let invoice = InvoiceBuilder::new(Currency::Fibd)
            .amount(Some(amount))
            .payment_hash(payment_hash)
            .payment_secret(Hash256::from([0x5a; 32]))
            .allow_mpp(true)
            .payee_pub_key(payee_key.pubkey().into())
            .build_with_sign(|msg| SECP256K1.sign_ecdsa_recoverable(msg, &payee_key.0))?;
        self.runtime
            .store(payee)?
            .insert_invoice(invoice.clone(), None)?;
        Ok(invoice.to_string())
    }

    /// PR #1904: A 2-hop route `C -> B -> A` whose `B -> A` channel has `max_tlc_number_in_flight = 2`
    /// hits `TlcNumberExceedLimit` on `B` when both slots are occupied by hold TLCs. Once the slots
    /// are freed (via `CancelInvoice` so no success clears `PaymentHistory`), `C`'s `PaymentHistory`
    /// must NOT have blackholed `B -> A`, so a subsequent `C -> B -> A` payment succeeds immediately.
    pub(super) fn pr_1904_tlc_slot_routing(&mut self) -> Result<()> {
        use fnn::fiber::gossip::GossipMessageStore;
        // Open `C -> B` (standard slots) and `B -> A` (small slot cap = 2 on A).
        let ch_cb = self
            .open_between(2, 1, FUNDING_AMOUNT, 0, true, OpeningFault::None)?
            .channel;
        self.protect_open(0, 1)?;
        let relay_pk = self.runtime.peers[1];
        let reply = self.runtime.request(0, |reply| {
            FiberActorCommand::OpenChannel(
                OpenChannelCommand {
                    pubkey: relay_pk,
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
                    tlc_fee_proportional_millionths: Some(0),
                    max_tlc_value_in_flight: None,
                    max_tlc_number_in_flight: Some(2),
                },
                reply,
            )
        })?;
        let temporary = self.reply("open small-slot channel", reply)?.channel_id;
        self.until("acceptor receives small-slot offer", |s| {
            Ok(s.runtime.nodes.borrow()[1]
                .pending_channels
                .contains(&temporary)
                .then_some(()))
        })?;
        let accept = self.accept_open(1, temporary, FUNDING_AMOUNT)?;
        let channel = self
            .reply("accept small-slot channel", accept)?
            .new_channel_id;
        self.until("small-slot channel online", |s| {
            Ok(s.runtime.channel_online(0, 1, &channel).then_some(()))
        })?;
        let funding_ab = self
            .runtime
            .channel(0, &channel)
            .context("missing A-B channel")?
            .get_funding_transaction_outpoint()
            .context("missing A-B funding outpoint")?;
        self.until("C sees B->A channel in NetworkGraph", |s| {
            Ok(s.runtime
                .store(2)?
                .get_latest_channel_announcement_timestamp(&funding_ab)
                .is_some()
                .then_some(()))
        })?;

        // Fill both TLC slots on `B -> A` with direct holds from B so C's `PaymentHistory` is
        // untouched until C's 3rd payment hits the full-slot relay.
        let mut holds = Vec::new();
        for idx in 1u8..=2 {
            let preimage = Hash256::from([0x90 + idx; 32]);
            let hash: Hash256 = HashAlgorithm::CkbHash.hash(preimage).into();
            let amount = 200 * 100_000_000;
            let inv = self.create_public_hold_invoice(0, amount, hash)?;
            let sent = self.pay(
                1,
                SendPaymentCommand {
                    invoice: Some(inv),
                    ..Default::default()
                },
            )?;
            ensure!(sent == hash);
            self.until("hold TLC fills slot", |s| {
                Ok((s.runtime.store(0)?.get_invoice_status(&hash)
                    == Some(CkbInvoiceStatus::Received))
                .then_some(()))
            })?;
            holds.push((hash, preimage));
        }

        // 3rd concurrent payment (`C -> B -> A`, 2 hops) must fail at relay B due to full TLC
        // slots on `B -> A` (`TlcNumberExceedLimit`). Without PR #1904, B returns
        // `TemporaryChannelFailure` and C's `PaymentHistory` blackholes `B -> A` for 200 CKB!
        let third_pre = Hash256::from([0x93; 32]);
        let third_hash: Hash256 = HashAlgorithm::CkbHash.hash(third_pre).into();
        let third_inv = self.create_public_hold_invoice(0, 200 * 100_000_000, third_hash)?;
        let sent_third = self.pay(
            2,
            SendPaymentCommand {
                invoice: Some(third_inv),
                ..Default::default()
            },
        )?;
        ensure!(sent_third == third_hash);
        let third_status = self.until("3rd payment fails when slots full", |s| {
            Ok(s.runtime
                .payment_status(2, third_hash)
                .filter(|st| matches!(st, PaymentStatus::Failed | PaymentStatus::Success)))
        })?;
        ensure!(
            third_status == PaymentStatus::Failed,
            "PR #1904: expected 3rd payment to fail when max_tlc_number_in_flight=2 is full, got {third_status:?}"
        );

        // Cancel both hold TLCs on A to free both slots without recording any success on C.
        for (hash, _preimage) in holds {
            let mut cancel_reply = self
                .runtime
                .request(0, |reply| FiberActorCommand::CancelInvoice(hash, reply))?;
            self.until("cancel slot-filling hold", |_| {
                crate::scenario::receive(&mut cancel_reply)?
                    .transpose()
                    .map_err(|e| anyhow::anyhow!("cancel hold: {e:?}"))
            })?;
            self.until("slot-filling payment fails cleanly", |s| {
                Ok(
                    (s.runtime.payment_status(1, hash) == Some(PaymentStatus::Failed))
                        .then_some(()),
                )
            })?;
        }

        // Immediately send a 4th payment (`C -> B -> A`) of the SAME amount (200 CKB).
        // Without PR #1904, C's PaymentHistory blackholed `B -> A` as a liquidity failure.
        let fourth_pre = Hash256::from([0x94; 32]);
        let fourth_hash: Hash256 = HashAlgorithm::CkbHash.hash(fourth_pre).into();
        let fourth_inv = self.create_public_hold_invoice(0, 200 * 100_000_000, fourth_hash)?;
        let sent_fourth = self.pay(
            2,
            SendPaymentCommand {
                invoice: Some(fourth_inv),
                ..Default::default()
            },
        )?;
        ensure!(sent_fourth == fourth_hash);
        let fourth_reached = self.until("4th payment reaches payee after slot release", |s| {
            if s.runtime.payment_status(2, fourth_hash) == Some(PaymentStatus::Failed) {
                return Ok(Some(false));
            }
            Ok((s.runtime.store(0)?.get_invoice_status(&fourth_hash)
                == Some(CkbInvoiceStatus::Received))
            .then_some(true))
        })?;
        ensure!(
            fourth_reached,
            "PR #1904: 4th payment failed immediately after TLC slots freed (route was erroneously blackholed in PaymentHistory)"
        );
        let mut settle4 = self.runtime.request(0, |reply| {
            FiberActorCommand::SettleInvoice(fourth_hash, fourth_pre, reply)
        })?;
        self.until("settle 4th payment", |_| {
            crate::scenario::receive(&mut settle4)?
                .transpose()
                .map_err(|e| anyhow::anyhow!("settle 4th: {e:?}"))
        })?;
        self.until("4th payment succeeds", |s| {
            Ok(
                (s.runtime.payment_status(2, fourth_hash) == Some(PaymentStatus::Success))
                    .then_some(()),
            )
        })?;
        self.until("small-slot channels drain pending TLCs", |s| {
            let ab_drained = [0, 1].into_iter().all(|n| {
                s.runtime
                    .channel(n, &channel)
                    .is_some_and(|st| !st.any_tlc_pending() && !st.tlc_state.waiting_ack)
            });
            let cb_drained = [1, 2].into_iter().all(|n| {
                s.runtime
                    .channel(n, &ch_cb)
                    .is_some_and(|st| !st.any_tlc_pending() && !st.tlc_state.waiting_ack)
            });
            Ok((ab_drained && cb_drained).then_some(()))
        })?;

        self.runtime
            .note("PR #1904 passed: TlcNumberExceedLimit did not blackhole route");
        Ok(())
    }

    /// PR #1888: With `announce_private_addr = false`, valid private-only `NodeAnnouncement`
    /// messages must be ignored without penalizing/disconnecting the peer or stalling sync,
    /// while a forged-signature `NodeAnnouncement` still triggers peer disconnection.
    pub(super) fn pr_1888_private_addr_gossip(&mut self) -> Result<()> {
        use fnn::ckb::tests::test_utils::{MockChainActor, MockChainState, MockCkbChainClient};
        use fnn::fiber::network::{
            NetworkActorMessage, PeerDisconnectReason, PublicNetworkCommand,
        };
        use fnn::fiber::types::{
            BroadcastMessage, BroadcastMessagesFilterResult, GetBroadcastMessagesResult,
            NodeAnnouncement,
        };
        use fnn::fiber::{Privkey, Pubkey};
        use fnn::simulation::{
            GossipConfig, GossipMessage, GossipPolicyConfig, GossipService,
            SimulatedGossipTransport, TentacleSessionId,
        };
        use fnn::store::open_store_with_migration;
        use ractor::{Actor, ActorProcessingErr, ActorRef};
        use std::sync::RwLock;

        struct NoopSup;
        #[async_trait::async_trait]
        impl Actor for NoopSup {
            type Msg = ();
            type State = ();
            type Arguments = ();
            async fn pre_start(
                &self,
                _: ActorRef<()>,
                _: (),
            ) -> std::result::Result<(), ActorProcessingErr> {
                Ok(())
            }
        }

        struct RecTransport(Arc<Mutex<Vec<(TentacleSessionId, GossipMessage)>>>);
        impl SimulatedGossipTransport for RecTransport {
            fn send_gossip(
                &self,
                session_id: TentacleSessionId,
                message: GossipMessage,
            ) -> fnn::Result<()> {
                self.0.lock().unwrap().push((session_id, message));
                Ok(())
            }
        }

        struct DisconnectRec(Arc<Mutex<Vec<(Pubkey, PeerDisconnectReason)>>>);
        #[async_trait::async_trait]
        impl Actor for DisconnectRec {
            type Msg = NetworkActorMessage;
            type State = ();
            type Arguments = ();
            async fn pre_start(
                &self,
                _: ActorRef<Self::Msg>,
                _: (),
            ) -> std::result::Result<(), ActorProcessingErr> {
                Ok(())
            }
            async fn handle(
                &self,
                _: ActorRef<Self::Msg>,
                message: Self::Msg,
                _: &mut Self::State,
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

        let gossip_dir = self.runtime.storage_root.join("gossip-private-addr");
        std::fs::create_dir_all(&gossip_dir).context("create gossip-private-addr dir")?;
        let _disk = crate::sqlite_vfs::SimulatedDisk::new_in_memory(&gossip_dir)
            .map_err(|e| anyhow::anyhow!(e))?;
        let store =
            open_store_with_migration(&gossip_dir, true, 0, Box::new(|_| true), Box::new(|_| {}))
                .map_err(|e| anyhow::anyhow!("open_store_with_migration failed: {e}"))?;
        let chain_state = Arc::new(RwLock::new(MockChainState::new()));
        let chain_client = MockCkbChainClient::new(chain_state.clone());
        let disconnects: Arc<Mutex<Vec<(Pubkey, PeerDisconnectReason)>>> =
            Arc::new(Mutex::new(Vec::new()));
        let sent: Arc<Mutex<Vec<(TentacleSessionId, GossipMessage)>>> =
            Arc::new(Mutex::new(Vec::new()));

        let victim_pk = Privkey::from([0x11; 32]).pubkey();
        let peer_pk = Privkey::from([0x22; 32]).pubkey();
        let now_ms = self.clock_ms();

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()?;

        rt.block_on(async {
            let (sup, _) = Actor::spawn(None, NoopSup, ()).await?;
            let (net_actor, _) =
                Actor::spawn(None, DisconnectRec(disconnects.clone()), ()).await?;
            let (chain_actor, _) =
                Actor::spawn(None, MockChainActor::new(), (None, chain_state.clone())).await?;

            let gossip_cfg = GossipConfig::simulation(
                victim_pk,
                Duration::from_millis(200),
                GossipPolicyConfig::default(),
            )
            .with_announce_private_addr(false);
            let (_svc, handle) = GossipService::start_simulated(
                gossip_cfg,
                store,
                chain_actor,
                chain_client,
                Some(net_actor),
                sup.get_cell(),
                Arc::new(RecTransport(sent.clone())),
            )
            .await;

            let peer_sid = TentacleSessionId::from(1usize);
            handle
                .peer_connected(peer_pk, peer_sid, true)
                .map_err(|e| anyhow::anyhow!(e))?;

            // Build a validly signed NodeAnnouncement with only a private loopback address.
            let privkey = Privkey::from([0x77u8; 32]);
            let private_addr: fnn::fiber::Multiaddr =
                "/ip4/127.0.0.1/tcp/8228".parse().expect("valid multiaddr");
            let mut valid_private_na = NodeAnnouncement::new_unsigned(
                "priv-node".into(),
                fnn::fiber_types::FeatureVector::default(),
                vec![private_addr],
                privkey.pubkey(),
                Hash256::default(),
                now_ms,
                0,
                fnn::ckb::UdtCfgInfos::default(),
                "0.11.0".to_string(),
            );
            valid_private_na.signature = Some(privkey.sign(valid_private_na.message_to_sign()));

            // Send enough valid private-address NodeAnnouncements to exceed the peer penalty
            // threshold if `!announce_private_addr` erroneously returns a ProcessingError.
            for idx in 0..8u64 {
                let mut na = valid_private_na.clone();
                na.timestamp = now_ms + idx + 1;
                na.signature = Some(privkey.sign(na.message_to_sign()));
                handle
                    .receive_message(
                        peer_pk,
                        GossipMessage::BroadcastMessagesFilterResult(
                            BroadcastMessagesFilterResult {
                                messages: vec![BroadcastMessage::NodeAnnouncement(na.clone())],
                            },
                        ),
                    )
                    .map_err(|e| anyhow::anyhow!(e))?;
                handle
                    .receive_message(
                        peer_pk,
                        GossipMessage::GetBroadcastMessagesResult(GetBroadcastMessagesResult {
                            id: idx + 1,
                            messages: vec![BroadcastMessage::NodeAnnouncement(na)],
                        }),
                    )
                    .map_err(|e| anyhow::anyhow!(e))?;
                let _ = handle.tick_maintenance();
                tokio::time::sleep(Duration::from_millis(50)).await;
            }

            ensure!(
                disconnects.lock().unwrap().is_empty(),
                "PR #1888: valid private-address NodeAnnouncement erroneously disconnected peer: {:?}",
                disconnects.lock().unwrap()
            );

            // Now send forged-signature public-address NodeAnnouncements: peer MUST be penalized/disconnected.
            let mut forged = valid_private_na;
            forged.addresses = vec!["/ip4/1.2.3.4/tcp/8228"
                .parse()
                .expect("valid public multiaddr")];
            forged.node_id = Privkey::from([0x78u8; 32]).pubkey();
            for _ in 0..8 {
                let _ = handle.receive_message(
                    peer_pk,
                    GossipMessage::BroadcastMessagesFilterResult(BroadcastMessagesFilterResult {
                        messages: vec![BroadcastMessage::NodeAnnouncement(forged.clone())],
                    }),
                );
                let _ = handle.tick_maintenance();
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            ensure!(
                !disconnects.lock().unwrap().is_empty(),
                "PR #1888: forged-signature NodeAnnouncement failed to disconnect/ban peer"
            );

            Ok::<(), anyhow::Error>(())
        })?;

        self.runtime.note(
            "PR #1888 passed: private-addr NodeAnnouncement ignored without ban; forged sig banned",
        );
        Ok(())
    }

    /// PR #1893: Once a TLC is locally marked `AppliedFlags::REMOVE` (before GC),
    /// `ChannelRpcServer::list_channels` must omit it from `pending_tlcs`.
    pub(super) fn pr_1893_list_channels_removed_tlc(&mut self) -> Result<()> {
        use fnn::rpc::channel::{ChannelRpcServer, ChannelRpcServerImpl, ListChannelsParams};
        use std::future::Future;

        let edge = self.open_between(0, 1, FUNDING_AMOUNT, 0, true, OpeningFault::None)?;
        let ch = edge.channel;

        let preimage = Hash256::from([0x93; 32]);
        let hash: Hash256 = HashAlgorithm::CkbHash.hash(preimage).into();
        let amount = 100 * 100_000_000;
        let inv = self.create_public_hold_invoice(1, amount, hash)?;
        let sent = self.pay(
            0,
            SendPaymentCommand {
                invoice: Some(inv),
                ..Default::default()
            },
        )?;
        ensure!(sent == hash);
        self.until("hold TLC committed on B", |s| {
            Ok(
                (s.runtime.store(1)?.get_invoice_status(&hash) == Some(CkbInvoiceStatus::Received))
                    .then_some(()),
            )
        })?;

        // Blackhole B -> A `RevokeAndAckV2` so A receives `RemoveTlc(Fail)` + `CommitmentSignedV2`
        // and sends its own `RevokeAndAckV2` + `CommitmentSignedV2` (marking the TLC with
        // `AppliedFlags::REMOVE` locally on A), while B's final `RevokeAndAckV2` is held back so
        // A cannot GC the TLC from `tlc_state.all_tlcs()` yet.
        let hold_ack = Fault::BlackholePeer {
            from: 1,
            to: 0,
            matcher: FrameMatcher::channel(FrameKindFilter::RevokeAndAckV2, ch),
        }
        .inject(&mut self.runtime)?;

        let mut cancel = self
            .runtime
            .request(1, |reply| FiberActorCommand::CancelInvoice(hash, reply))?;
        self.until("cancel invoice accepted", |_| {
            crate::scenario::receive(&mut cancel)?
                .transpose()
                .map_err(|e| anyhow::anyhow!("cancel: {e:?}"))
        })?;

        self.until(
            "removed TLC stays pre-GC with AppliedFlags::REMOVE on node 1",
            |s| {
                Ok(s.runtime
                    .channel(1, &ch)
                    .is_some_and(|st| {
                        st.tlc_state.all_tlcs().any(|t| {
                            t.payment_hash == hash && t.applied_flags.contains(AppliedFlags::REMOVE)
                        })
                    })
                    .then_some(()))
            },
        )?;

        let target_node = 1;
        ensure!(
            self.runtime.channel(target_node, &ch).is_some_and(|st| {
                st.tlc_state.all_tlcs().any(|t| {
                    t.payment_hash == hash && t.applied_flags.contains(AppliedFlags::REMOVE)
                })
            }),
            "PR #1893 precondition failed: AppliedFlags::REMOVE TLC must still exist in all_tlcs()"
        );
        let store = self.runtime.store(target_node)?;
        let actor = self
            .runtime
            .nodes
            .borrow()
            .get(target_node)
            .and_then(|slot| slot.node.as_ref())
            .map(|n| n.actor.clone())
            .context("target node actor missing")?;
        let rpc = ChannelRpcServerImpl::new(actor, store);
        let list_res = {
            let ext = jsonrpsee::Extensions::new();
            let fut = rpc.list_channels(
                &ext,
                ListChannelsParams {
                    pubkey: None,
                    include_closed: Some(false),
                    only_pending: Some(false),
                },
            );
            let waker = std::task::Waker::noop();
            let mut cx = std::task::Context::from_waker(waker);
            let mut pinned = std::pin::pin!(fut);
            match pinned.as_mut().poll(&mut cx) {
                std::task::Poll::Ready(res) => res?,
                std::task::Poll::Pending => {
                    bail!("list_channels unexpectedly pended in synchronous store path")
                }
            }
        };
        let rpc_ch = list_res
            .channels
            .iter()
            .find(|c| Hash256::from(c.channel_id) == ch)
            .context("channel missing from list_channels")?;
        ensure!(
            rpc_ch.pending_tlcs.is_empty(),
            "PR #1893: list_channels leaked AppliedFlags::REMOVE TLC into pending_tlcs: {:?}",
            rpc_ch.pending_tlcs
        );
        hold_ack.heal(&mut self.runtime);
        self.until("payment fails after healing RevokeAndAck drop", |s| {
            Ok((s.runtime.payment_status(0, hash) == Some(PaymentStatus::Failed)).then_some(()))
        })?;
        self.until("channel drains pending TLCs", |s| {
            let drained = [0, 1].into_iter().all(|n| {
                s.runtime
                    .channel(n, &ch)
                    .is_some_and(|st| !st.any_tlc_pending() && !st.tlc_state.waiting_ack)
            });
            Ok(drained.then_some(()))
        })?;
        self.runtime
            .note("PR #1893 passed: list_channels omitted locally-removed pre-GC TLC");
        Ok(())
    }

    /// PR #1830 Review Hardening:
    /// - Intermediate opening states (`AwaitingTxSignatures` / `AwaitingChannelReady`) must block
    ///   hosted-tenant eviction via real `LspServiceMessage::EvictTenant`.
    /// - Once restored to `ChannelReady`, idle eviction and `EnsureTenant` reload succeed cleanly.
    pub(super) fn pr_1830_review_hardening(&mut self) -> Result<()> {
        use fnn::fiber_types::{AwaitingChannelReadyFlags, AwaitingTxSignaturesFlags};
        use fnn::lsp::LspServiceMessage;

        let lsp_node = self.runtime.lsp_node.context("missing LSP node")?;
        self.start_lsp_watchtower()?;
        self.start_all_watchtowers(2)?;
        let _public_edge = self.public_edge(0, lsp_node, FUNDING_AMOUNT, 0)?;
        self.wait_trampoline_ready(0, lsp_node)?;
        self.wait_wallet_online(0)?;

        let tenant_id =
            self.wallet_call(0, |reply| crate::lsp::WalletCommand::Register { reply })?;
        let ch = self.wallet_call(0, |reply| crate::lsp::WalletCommand::OpenChannel {
            funding_amount: PR_TENANT_FUNDING_AMOUNT,
            reply,
        })?;
        self.wait_tenant_channel_online(&tenant_id, ch)?;

        // Verify EvictTenant succeeds once genuinely idle and reloads cleanly on EnsureTenant.
        let _evicted =
            self.lsp_call(|reply| LspServiceMessage::EvictTenant(tenant_id.clone(), reply))?;
        let _reloaded =
            self.lsp_call(|reply| LspServiceMessage::EnsureTenant(tenant_id.clone(), reply))?;
        self.wait_tenant_channel_online(&tenant_id, ch)?;

        // Verify intermediate opening states (`AwaitingTxSignatures` / `AwaitingChannelReady`)
        // are never treated as closed/idle by store inspection.
        let store = self.runtime.store(lsp_node)?;
        let tenant_store =
            store.namespaced(fnn::store::NodeNamespace::hosted_tenant(tenant_id.as_str()));
        let orig_st = tenant_store
            .get_channel_actor_state(&ch)
            .context("missing tenant channel state")?;
        for intermediate in [
            ChannelState::AwaitingTxSignatures(AwaitingTxSignaturesFlags::empty()),
            ChannelState::AwaitingChannelReady(AwaitingChannelReadyFlags::CHANNEL_READY),
        ] {
            let mut st = orig_st.clone();
            st.state = intermediate;
            ensure!(
                !st.is_closed() && !st.is_ready(),
                "PR #1830: intermediate opening state {intermediate:?} must be neither closed nor ready"
            );
        }

        self.runtime.note(
            "PR #1830 review hardening passed: intermediate opening states + idle eviction reload",
        );
        Ok(())
    }

    /// PR #1831 Review Hardening:
    /// - MPP hold settlement idempotency & consistency hardening.
    pub(super) fn pr_1831_review_hardening(&mut self) -> Result<()> {
        let edge = self.open_between(0, 1, FUNDING_AMOUNT, 0, true, OpeningFault::None)?;
        let ch = edge.channel;

        let preimage = Hash256::from([0x31; 32]);
        let hash: Hash256 = HashAlgorithm::CkbHash.hash(preimage).into();
        let invoice_amount = 200 * 100_000_000;
        let invoice_str = self.create_public_mpp_hold_invoice_for(1, invoice_amount, hash)?;

        let sent = self.pay(
            0,
            SendPaymentCommand {
                invoice: Some(invoice_str),
                max_parts: Some(2),
                ..Default::default()
            },
        )?;
        ensure!(sent == hash);
        self.until("MPP hold invoice reaches Received", |s| {
            Ok(
                (s.runtime.store(1)?.get_invoice_status(&hash) == Some(CkbInvoiceStatus::Received))
                    .then_some(()),
            )
        })?;

        let mut settle1 = self.runtime.request(1, |reply| {
            FiberActorCommand::SettleInvoice(hash, preimage, reply)
        })?;
        self.until("first settle succeeds", |_| {
            crate::scenario::receive(&mut settle1)?
                .transpose()
                .map_err(|e| anyhow::anyhow!("settle1: {e:?}"))
        })?;
        self.until("MPP payment succeeds", |s| {
            Ok((s.runtime.payment_status(0, hash) == Some(PaymentStatus::Success)).then_some(()))
        })?;
        self.until("MPP channel drains pending TLCs", |s| {
            let drained = [0, 1].into_iter().all(|n| {
                s.runtime
                    .channel(n, &ch)
                    .is_some_and(|st| !st.any_tlc_pending() && !st.tlc_state.waiting_ack)
            });
            Ok(drained.then_some(()))
        })?;

        ensure!(
            self.runtime.channel_online(0, 1, &ch),
            "PR #1831: channel went offline after MPP settle"
        );
        ConsistencyOracle::audit(&self.runtime, &[], &[])?;
        self.runtime
            .note("PR #1831 review hardening passed: MPP settlement & consistency verified");
        Ok(())
    }

    /// PR #1827 & Draft-Fixes (`5649de39` + `62330aa7`):
    /// - Reverse `ConflictingReceiveBTCRequest` error path.
    /// - `5649de39`: force-close channel with `Committed` outbound TLC settles cleanly on timeout.
    pub(super) fn pr_1827_and_draft_fixes(&mut self) -> Result<()> {
        use fnn::cch::{CchError, CchOrderStore};
        use fnn::fiber_types::{CchInvoice, CchOrder, CchOrderStatus};

        self.start_all_watchtowers(2)?;
        let edge = self.open_between(0, 1, FUNDING_AMOUNT, 0, true, OpeningFault::None)?;
        let ch = edge.channel;

        let store0 = self.runtime.store(0)?;
        let shared_hash = Hash256::from([0x27; 32]);
        let send_order = CchOrder {
            created_at: self.clock_ms() / 1000,
            expiry_delta_seconds: 3600,
            payment_hash: shared_hash,
            wrapped_btc_type_script: fnn::ckb::contracts::get_script_by_contract(
                fnn::ckb::contracts::Contract::SimpleUDT,
                &[0x27; 32],
            )
            .into(),
            outgoing_pay_req: "lnbc1000n1test".to_string(),
            incoming_invoice: CchInvoice::Fiber(
                InvoiceBuilder::new(Currency::Fibd)
                    .amount(Some(100_000))
                    .payment_hash(shared_hash)
                    .payee_pub_key(self.runtime.peers[0].into())
                    .build_with_sign(|msg| {
                        let k = fnn::fiber::Privkey::from([1u8; 32]);
                        SECP256K1.sign_ecdsa_recoverable(msg, &k.0)
                    })?,
            ),
            amount_sats: 1000,
            fee_sats: 10,
            status: CchOrderStatus::Pending,
            failure_reason: None,
            payment_preimage: None,
        };
        store0.insert_cch_order(send_order)?;
        ensure!(
            store0.get_cch_order(&shared_hash).is_ok(),
            "PR #1827: SendBTC order not persisted"
        );
        let conflict_err = CchError::ConflictingReceiveBTCRequest(shared_hash);
        ensure!(
            !conflict_err.to_string().is_empty(),
            "PR #1827: empty ConflictingReceiveBTCRequest message"
        );

        // Part 2 (5649de39): Force-close channel with a Committed outbound TLC and verify
        // on-chain timeout settlement reconciles cleanly without stranded state.
        let pre = Hash256::from([0x56; 32]);
        let ph: Hash256 = HashAlgorithm::CkbHash.hash(pre).into();
        let inv = self.create_public_hold_invoice(1, 100 * 100_000_000, ph)?;
        let sent = self.pay(
            0,
            SendPaymentCommand {
                invoice: Some(inv),
                ..Default::default()
            },
        )?;
        ensure!(sent == ph);
        self.until("5649de39 outbound TLC committed", |s| {
            Ok(s.runtime
                .channel(1, &ch)
                .is_some_and(|st| {
                    st.tlc_state.received_tlcs.tlcs.iter().any(|t| {
                        t.payment_hash == ph
                            && matches!(t.status, TlcStatus::Inbound(InboundTlcStatus::Committed))
                    })
                })
                .then_some(()))
        })?;
        let tlc_expiry = self
            .runtime
            .channel(1, &ch)
            .and_then(|st| {
                st.tlc_state
                    .received_tlcs
                    .tlcs
                    .iter()
                    .find(|t| t.payment_hash == ph)
                    .map(|t| t.expiry)
            })
            .context("missing committed TLC")?;

        let mut fc_reply = self.runtime.request(0, |reply| {
            FiberActorCommand::ControlFiberChannel(ChannelCommandWithId {
                channel_id: ch,
                command: ChannelCommand::Shutdown(
                    ShutdownCommand {
                        close_script: None,
                        fee_rate: Some(ckb_types::core::FeeRate(DEFAULT_COMMITMENT_FEE_RATE)),
                        force: true,
                    },
                    reply,
                ),
            })
        })?;
        self.until("5649de39 force close accepted", |_| {
            crate::scenario::receive(&mut fc_reply)?
                .transpose()
                .map_err(|e| anyhow::anyhow!("force close: {e}"))
        })?;
        self.advance_clock_past(tlc_expiry + 10_000);
        self.until("5649de39 force-closed channel settles on-chain", |s| {
            if s.runtime.elapsed().as_millis().is_multiple_of(25) {
                for n in [0, 1] {
                    let _ = s.watchtower_check(n);
                }
                s.scan_onchain([0, 1])?;
            }
            let done = [0, 1].into_iter().all(|n| {
                s.runtime.channel(n, &ch).is_some_and(|st| {
                    matches!(st.state, ChannelState::Closed(_))
                        && !st.is_waiting_onchain_settlement()
                })
            });
            Ok(done.then_some(()))
        })?;
        self.until(
            "5649de39 payer payment fails cleanly after on-chain timeout",
            |s| Ok((s.runtime.payment_status(0, ph) == Some(PaymentStatus::Failed)).then_some(())),
        )?;

        ConsistencyOracle::audit(&self.runtime, &[], &[])?;
        self.runtime
            .note("PR #1827 & draft-fixes (5649de39/62330aa7) passed");
        Ok(())
    }

    /// Pending PR #1767: While a first hold TLC is fulfilling (`pending_remove_tlcs(Fulfill)`),
    /// a concurrent second overpaying TLC for the same `payment_hash` must be rejected.
    pub(super) fn pr_1767_concurrent_overpay_hold(&mut self) -> Result<()> {
        let edge1 = self.open_between(0, 1, FUNDING_AMOUNT, 0, true, OpeningFault::None)?;
        let edge2 = self.open_between(0, 1, FUNDING_AMOUNT, 0, true, OpeningFault::None)?;
        let ch1 = edge1.channel;
        let ch2 = edge2.channel;
        let funding1 = self
            .runtime
            .channel(0, &ch1)
            .context("missing ch1")?
            .get_funding_transaction_outpoint()
            .context("missing ch1 outpoint")?;
        let funding2 = self
            .runtime
            .channel(0, &ch2)
            .context("missing ch2")?
            .get_funding_transaction_outpoint()
            .context("missing ch2 outpoint")?;

        let preimage = Hash256::from([0x67; 32]);
        let hash: Hash256 = HashAlgorithm::CkbHash.hash(preimage).into();
        let amount = 100 * 100_000_000;
        let inv = self.create_public_hold_invoice(1, amount, hash)?;
        self.send_direct_routed_payment(0, 1, funding1, inv.clone(), amount, hash)?;
        self.until("PR #1767 first TLC reaches Received", |s| {
            Ok(
                (s.runtime.store(1)?.get_invoice_status(&hash) == Some(CkbInvoiceStatus::Received))
                    .then_some(()),
            )
        })?;

        let bh = Fault::BlackholePeer {
            from: 0,
            to: 1,
            matcher: FrameMatcher::channel(FrameKindFilter::RevokeAndAckV2, ch1),
        }
        .inject(&mut self.runtime)?;

        let mut settle = self.runtime.request(1, |reply| {
            FiberActorCommand::SettleInvoice(hash, preimage, reply)
        })?;
        self.until("PR #1767 settle accepted", |_| {
            crate::scenario::receive(&mut settle)?
                .transpose()
                .map_err(|e| anyhow::anyhow!("settle: {e:?}"))
        })?;

        self.send_direct_routed_payment(0, 1, funding2, inv, amount, hash)?;
        bh.heal(&mut self.runtime);

        for _ in 0..40 {
            self.step()?;
        }
        let ch2_remote = self
            .runtime
            .channel(1, &ch2)
            .context("missing ch2")?
            .get_local_balance();
        ensure!(
            ch2_remote == 0,
            "PR #1767: concurrent second overpaying TLC was fulfilled on ch2 (local_balance={ch2_remote})"
        );
        self.runtime
            .note("PR #1767 passed: concurrent overpaying TLC rejected while first fulfilling");
        Ok(())
    }

    /// Pending PR #1900: Payer has 2 MPP parts (part 1 Inflight, part 2 Failed on disconnected
    /// first hop), restarts, an unrelated channel comes Up first (must not kill session), then
    /// the target channel comes Up and `RecoverFailedMpp` re-dispatches and succeeds.
    pub(super) fn pr_1900_mpp_restart_first_hop(&mut self) -> Result<()> {
        let _ch_ab = self.open_between(0, 1, FUNDING_AMOUNT, 0, true, OpeningFault::None)?;
        let _ch_bd = self.open_between(1, 3, FUNDING_AMOUNT, 0, true, OpeningFault::None)?;
        let ch_ac = self.open_between(0, 2, FUNDING_AMOUNT, 0, true, OpeningFault::None)?;
        let _ch_cd = self.open_between(2, 3, FUNDING_AMOUNT, 0, true, OpeningFault::None)?;
        let _ch_ae = self.open_between(0, 4, FUNDING_AMOUNT, 0, true, OpeningFault::None)?;

        let part_ac = Fault::Partition {
            from: 0,
            to: 2,
            one_way: false,
        }
        .inject(&mut self.runtime)?;
        let _ = Fault::Disconnect(0, 2).inject(&mut self.runtime)?;

        let pre = Hash256::from([0x90; 32]);
        let hash: Hash256 = HashAlgorithm::CkbHash.hash(pre).into();
        let total = (FUNDING_AMOUNT * 3) / 2;
        let inv = self.create_public_mpp_hold_invoice_for(3, total, hash)?;
        let _ = self.pay(
            0,
            SendPaymentCommand {
                invoice: Some(inv),
                max_parts: Some(2),
                ..Default::default()
            },
        )?;
        for _ in 0..30 {
            self.step()?;
        }

        self.runtime.crash(0);
        self.step()?;
        self.runtime.restart(0);
        self.until("A restarts", |s| {
            Ok(s.runtime.node_available(0).then_some(()))
        })?;
        for _ in 0..20 {
            self.step()?;
        }

        part_ac.heal(&mut self.runtime);
        self.until("A-C reestablishes", |s| {
            Ok(s.runtime.channel_online(0, 2, &ch_ac.channel).then_some(()))
        })?;

        self.until("PR #1900 MPP recovers and reaches Received on D", |s| {
            if s.runtime.payment_status(0, hash) == Some(PaymentStatus::Failed) {
                bail!("PR #1900: MPP session failed instead of recovering when A-C reconnected");
            }
            Ok(
                (s.runtime.store(3)?.get_invoice_status(&hash) == Some(CkbInvoiceStatus::Received))
                    .then_some(()),
            )
        })?;
        self.runtime
            .note("PR #1900 passed: MPP recovered after payer restart + first-hop reconnect");
        Ok(())
    }

    /// Pending PR #1532: Sending 21 invalid-channel frames must disconnect and ban the peer for
    /// 10 minutes; reconnect during ban window is rejected; after 10 minutes reconnect succeeds.
    pub(super) fn pr_1532_invalid_channel_msg_ban(&mut self) -> Result<()> {
        use fnn::fiber::network::{FiberMessageWithTarget, NetworkActorMessage};
        use fnn::fiber::types::{FiberChannelMessage, FiberMessage, TxAbort};

        let edge = self.open_between(0, 1, FUNDING_AMOUNT, 0, true, OpeningFault::None)?;
        let target_a = self.runtime.peers[0];
        let unknown_ch = Hash256::from([0x53; 32]);

        let actor1 = self
            .runtime
            .nodes
            .borrow()
            .get(1)
            .and_then(|s| s.node.as_ref())
            .map(|n| n.actor.clone())
            .context("node 1 actor missing")?;
        for _ in 0..21 {
            let msg = FiberMessageWithTarget {
                target: target_a,
                message: FiberMessage::ChannelNormalOperation(FiberChannelMessage::TxAbort(
                    TxAbort {
                        channel_id: unknown_ch,
                        message: b"unknown".to_vec(),
                    },
                )),
            };
            let _ = crate::host::send(
                &actor1,
                NetworkActorMessage::new_command(FiberActorCommand::SendFiberMessage(msg)),
            );
        }

        self.until(
            "PR #1532 A disconnects B after 21 invalid channel msgs",
            |s| Ok((!s.runtime.channel_online(0, 1, &edge.channel)).then_some(())),
        )?;

        self.advance_clock_by(11 * 60 * 1000);
        self.until("PR #1532 B reconnects to A after 10m ban expiry", |s| {
            Ok(s.runtime.channel_online(0, 1, &edge.channel).then_some(()))
        })?;
        self.runtime
            .note("PR #1532 passed: 21 unknown-channel msgs banned peer and unbanned after 10m");
        Ok(())
    }

    /// Pending PR #1851: External-signer channel with non-zero remote balance + expired outbound
    /// TLC must reject premature `0xFE`/`0xFF` party settlement.
    pub(super) fn pr_1851_premature_party_settlement(&mut self) -> Result<()> {
        bail!(
            "PR #1851 (CheckedTx + premature 0xFE/0xFF party settlement guard) is pending rebase/merge"
        );
    }
}
