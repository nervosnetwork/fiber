use std::time::Duration;

use anyhow::{ensure, Context, Result};
use fnn::fiber::channel::{ChannelCommand, ChannelCommandWithId, ShutdownCommand};
use fnn::fiber::config::DEFAULT_FINAL_TLC_EXPIRY_DELTA;
use fnn::fiber::payment::SendPaymentWithRouterCommand;
use fnn::fiber::{ChannelState, FiberActorCommand, Hash256, NetworkActorMessage, PaymentStatus};
use fnn::fiber_types::{CloseFlags, HashAlgorithm, NodeId, RouterHop};
use fnn::invoice::{CkbInvoiceStatus, Currency, InvoiceBuilder, InvoiceStore};
use fnn::simulation::slow_mailbox;

use crate::chain_fault::{ChainEndpoint, ChainFault};
use fnn::watchtower::{WatchtowerMessage, WatchtowerStore};

use super::faults::Fault;
use super::{domain_rng, receive, Driver};
use crate::host::{FrameLoss, NAMES};
use crate::tower::{Tower, TowerMode, TowerRpcFault};

impl Driver {
    pub(super) fn shared_watchtower_contention(&mut self) -> Result<()> {
        use std::collections::BTreeSet;

        use ckb_types::packed::OutPoint;
        use fnn::ckb::contracts::{get_script_by_contract, Contract};
        use fnn::ckb::LocalSigner;
        use fnn::fiber::Privkey;

        let shared_tower = self.tower(0)?.clone();
        shared_tower.enabled.send_replace(true);
        self.until("shared external watchtower is ready", |_| {
            Ok(shared_tower.actor.borrow().is_some().then_some(()))
        })?;
        let edges = [
            self.public_edge(0, 2, super::FUNDING_AMOUNT, 0)?,
            self.public_edge(1, 3, super::FUNDING_AMOUNT, 0)?,
        ];
        let watched_store = shared_tower
            .store
            .borrow()
            .clone()
            .context("shared tower store")?;
        self.until(
            "both clients registered their channels on the same external tower",
            |_| {
                let rows = watched_store.get_watch_channels_with_nodes();
                Ok(edges
                    .iter()
                    .all(|edge| {
                        [edge.sender, edge.receiver].into_iter().all(|node| {
                            let owner = NodeId::from_bytes(vec![node as u8 + 1]);
                            rows.iter()
                                .any(|(id, data)| *id == owner && data.channel_id == edge.channel)
                        })
                    })
                    .then_some(()))
            },
        )?;

        // Put both shutdown commands in the actors' mailboxes before driving either reply.
        let [a, b] = edges.each_ref().map(|edge| {
            self.runtime.request(edge.sender, |reply| {
                FiberActorCommand::ControlFiberChannel(ChannelCommandWithId {
                    channel_id: edge.channel,
                    command: ChannelCommand::Shutdown(
                        ShutdownCommand {
                            close_script: None,
                            fee_rate: None,
                            force: true,
                        },
                        reply,
                    ),
                })
            })
        });
        self.reply("force close the first watched channel", a?)?;
        self.reply("force close the second watched channel", b?)?;
        let commitments =
            self.until("both commitments confirmed before the shared sweep", |s| {
                let [a, b] = edges
                    .each_ref()
                    .map(|edge| s.runtime.chain.funding_spend(edge.funding_tx));
                Ok(a.zip(b).map(|(a, b)| [a, b]))
            })?;
        for commitment in commitments {
            ensure!(
                self.runtime.chain.commitment_spend(commitment).is_none(),
                "commitment {commitment} was swept before both close requests were confirmed"
            );
        }
        ensure!(
            (1..4).all(|node| self
                .tower(node)
                .is_ok_and(|tower| tower.actor.borrow().is_none())),
            "a second fee-paying watchtower was active"
        );

        self.advance_clock_by(10_000);
        self.until("the shared watchtower settles both commitments", |s| {
            if s.runtime.elapsed().as_millis().is_multiple_of(50) {
                s.scan_onchain(0..4)?;
            }
            Ok(commitments
                .iter()
                .all(|&commitment| s.runtime.chain.commitment_settled(commitment))
                .then_some(()))
        })?;
        let fee_signer = LocalSigner::new(Privkey::from([0x57; 32]).into());
        let fee_lock = get_script_by_contract(Contract::Secp256k1Lock, fee_signer.pubkey_hash());
        let mut inputs = BTreeSet::new();
        for (edge, commitment) in edges.iter().zip(commitments) {
            self.finish_onchain_close([edge.sender, edge.receiver], edge.channel, commitment)?;
            let mut used_shared_fee_cell = false;
            for hash in self.runtime.chain.commitment_settlements(commitment) {
                let tx = self
                    .runtime
                    .chain
                    .confirmed_transaction(hash)
                    .context("missing sweep")?;
                for input in tx.input_pts_iter() {
                    ensure!(
                        inputs.insert(input.clone())
                            && self.runtime.chain.confirmed_spend(&input) == Some(hash),
                        "duplicate canonical sweep input {input}"
                    );
                    let previous = self
                        .runtime
                        .chain
                        .confirmed_transaction(input.tx_hash().into())
                        .context("missing sweep input transaction")?;
                    let index: u32 = input.index().into();
                    used_shared_fee_cell |= previous
                        .output(index as usize)
                        .is_some_and(|output| output.lock() == fee_lock);
                }
            }
            ensure!(
                used_shared_fee_cell,
                "commitment {commitment} did not use the shared fee wallet"
            );
            ensure!(
                self.runtime
                    .chain
                    .confirmed_spend(&OutPoint::new(edge.funding_tx.into(), 0))
                    == Some(commitment)
            );
        }
        self.runtime.note(format_args!(
            "shared external watchtower settled both commitments {commitments:?}"
        ));
        Ok(())
    }
    pub(super) fn confirm_force_close(
        &mut self,
        channel: Hash256,
        closer: usize,
        peer: usize,
    ) -> Result<Hash256> {
        self.runtime.note(format_args!(
            "chaos force close {}->{} channel={channel}",
            NAMES[closer], NAMES[peer]
        ));
        let reply = self.runtime.request(closer, |reply| {
            FiberActorCommand::ControlFiberChannel(ChannelCommandWithId {
                channel_id: channel,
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
        self.reply("broadcast force close", reply)?;
        let tx_hash = self.until("force close confirmed locally", |s| {
            Ok(s.runtime.channel(closer, &channel).and_then(|state| {
                if matches!(state.state, ChannelState::Closed(flags)
                    if flags.contains(CloseFlags::UNCOOPERATIVE_LOCAL))
                {
                    state.shutdown_transaction_hash.clone()
                } else {
                    None
                }
            }))
        })?;
        let check = self.runtime.request(peer, |reply| {
            FiberActorCommand::CheckChannelShutdown(channel, reply)
        })?;
        self.reply("peer queries force close on chain", check)?;
        self.until("peer observes the same confirmed force close", |s| {
            Ok(s.runtime
                .channel(peer, &channel)
                .filter(|state| {
                    matches!(state.state, ChannelState::Closed(flags)
                    if flags.contains(CloseFlags::UNCOOPERATIVE_REMOTE))
                })
                .filter(|state| state.shutdown_transaction_hash.as_ref() == Some(&tx_hash))
                .map(|_| ()))
        })?;
        let tx_hash = Hash256::from(tx_hash);
        self.runtime.note(format_args!(
            "chaos force close confirmed both sides tx={tx_hash}"
        ));
        Ok(tx_hash)
    }

    pub(super) fn watchtower_settlement(&mut self) -> Result<()> {
        self.start_watchtowers([0, 1])?;
        let channel = self.open_channel()?;
        self.settle_held_payment(channel, [0, 1], Hash256::from([17; 32]))
    }

    pub(super) fn watchtower_superseded(&mut self) -> Result<()> {
        self.watchtower_superseded_between(
            0,
            1,
            [
                Hash256::from([20; 32]),
                Hash256::from([21; 32]),
                Hash256::from([22; 32]),
            ],
        )
    }

    pub(super) fn run_seeded_superseded_multi_tlc_probe(&mut self, seed: u64) -> Result<()> {
        use rand::seq::IndexedRandom;
        use rand::Rng;

        let mut rng = domain_rng(seed, b"supersed");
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
        let preimages = [
            Hash256::from(rng.random::<[u8; 32]>()),
            Hash256::from(rng.random::<[u8; 32]>()),
            Hash256::from(rng.random::<[u8; 32]>()),
        ];
        self.watchtower_superseded_between(a, b, preimages)
    }

    fn watchtower_superseded_between(
        &mut self,
        a: usize,
        b: usize,
        [pre0, pre1, pre2]: [Hash256; 3],
    ) -> Result<()> {
        self.start_watchtowers([a, b])?;
        let channel = self
            .open_between(
                a,
                b,
                super::FUNDING_AMOUNT,
                0,
                false,
                super::funding::OpeningFault::None,
            )?
            .channel;
        let from = self
            .runtime
            .channel(a, &channel)
            .context("missing opener channel state")?;
        let funding = from
            .get_funding_transaction_outpoint()
            .context("funding output")?;

        let add_invoice = |driver: &mut Self,
                           payee: usize,
                           preimage: Hash256,
                           known_preimage: bool,
                           amount: u128|
         -> Result<(Hash256, String)> {
            let payment: Hash256 = HashAlgorithm::CkbHash.hash(preimage).into();
            let payee_key = fnn::fiber::Privkey::from([(payee + 1) as u8; 32]);
            let invoice = InvoiceBuilder::new(Currency::Fibd)
                .amount(Some(amount))
                .payment_hash(payment)
                .payee_pub_key(driver.runtime.peers[payee].into())
                .build_with_sign(|message| {
                    secp256k1::SECP256K1.sign_ecdsa_recoverable(message, &payee_key.0)
                })?;
            let invoice_string = invoice.to_string();
            let mut reply = driver.runtime.request(payee, |reply| {
                FiberActorCommand::AddInvoice(invoice, known_preimage.then_some(preimage), reply)
            })?;
            driver.until("invoice recorded", |_| {
                receive(&mut reply)?.transpose().map_err(Into::into)
            })?;
            Ok((payment, invoice_string))
        };

        let send_direct = |driver: &mut Self,
                           payer: usize,
                           payee: usize,
                           invoice_string: String,
                           amount: u128,
                           payment: Hash256|
         -> Result<()> {
            let reply = driver.runtime.request(payer, |reply| {
                FiberActorCommand::SendPaymentWithRouter(
                    SendPaymentWithRouterCommand {
                        invoice: Some(invoice_string),
                        router: vec![RouterHop {
                            target: driver.runtime.peers[payee],
                            channel_outpoint: funding.clone(),
                            amount_received: amount,
                            incoming_tlc_expiry: DEFAULT_FINAL_TLC_EXPIRY_DELTA,
                        }],
                        ..Default::default()
                    },
                    reply,
                )
            })?;
            ensure!(driver.reply("submit superseded probe", reply)?.payment_hash == payment);
            Ok(())
        };

        let amount0 = 400 * 100_000_000;
        let amount1 = 1_000 * 100_000_000;
        let amount2 = 500 * 100_000_000;
        let (p0, inv0) = add_invoice(self, a, pre0, false, amount0)?;
        let (p1, inv1) = add_invoice(self, b, pre1, false, amount1)?;
        let (p2, inv2) = add_invoice(self, a, pre2, false, amount2)?;

        // First commit hold invoice p0 (B->A) cleanly so A can reveal pre0 after force close.
        send_direct(self, b, a, inv0, amount0, p0)?;
        self.until("baseline hold invoice p0 committed on both sides", |s| {
            let received = s.runtime.nodes.borrow()[a]
                .node
                .as_ref()
                .and_then(|node| node.store.get_invoice_status(&p0))
                == Some(CkbInvoiceStatus::Received);
            let [sa, sb] = [a, b].map(|n| s.runtime.channel(n, &channel));
            Ok((received
                && sa.zip(sb).is_some_and(|(sa, sb)| {
                    !sa.tlc_state.waiting_ack && !sb.tlc_state.waiting_ack
                }))
            .then_some(()))
        })?;

        // Blackhole A's CommitmentSignedV2 for this channel so the link stays up while A is
        // waiting_ack on variant 1 ([p0, p1]) and B concurrently commits p2 (B->A).
        let hold_cs = Fault::BlackholePeer {
            from: a,
            to: b,
            matcher: crate::host::FrameMatcher::channel(
                crate::host::FrameKindFilter::CommitmentSignedV2,
                channel,
            ),
        }
        .inject(&mut self.runtime)?;
        send_direct(self, a, b, inv1, amount1, p1)?;
        self.until("A signs variant 1 while CommitmentSignedV2 is held", |s| {
            let a_waiting = s.runtime.channel(a, &channel).is_some_and(|state| {
                state.tlc_state.waiting_ack
                    && state.tlc_state.all_tlcs().any(|tlc| tlc.payment_hash == p1)
            });
            Ok((hold_cs.hit(&s.runtime) && a_waiting).then_some(()))
        })?;

        // Send p2 in the reverse direction (B->A) while A's variant-1 CS is still held.
        // Wait until A commits p2 AND B receives A's RevokeAndAckV2 for p2 before resetting
        // the link so B is not still waiting_ack when A resigns variant 2.
        send_direct(self, b, a, inv2, amount2, p2)?;
        self.until("A commits incoming p2 while variant-1 CS is held", |s| {
            let a_committed = s
                .runtime
                .channel(a, &channel)
                .is_some_and(|state| state.tlc_state.all_tlcs().any(|tlc| tlc.payment_hash == p2));
            let b_acked = s
                .runtime
                .channel(b, &channel)
                .is_some_and(|state| !state.tlc_state.waiting_ack);
            Ok((a_committed && b_acked).then_some(()))
        })?;
        hold_cs.heal(&mut self.runtime);

        let drop_ack = Fault::DropPeerFrame {
            from: b,
            to: a,
            rule: FrameLoss::RevokeAndAck(channel),
        }
        .inject(&mut self.runtime)?;
        self.runtime.reset_link(a, b);

        self.until(
            "A resigns the round with variant 2 and B's RevokeAndAckV2 is dropped",
            |s| {
                let b_committed = s.runtime.channel(b, &channel).is_some_and(|state| {
                    state.tlc_state.all_tlcs().any(|tlc| tlc.payment_hash == p1)
                });
                Ok((drop_ack.hit(&s.runtime) && b_committed).then_some(()))
            },
        )?;
        self.runtime.partition(a, b, false);
        drop_ack.heal(&mut self.runtime);

        let tower_a = self.server_tower(a)?.clone();
        let owner_a = self.tower_owner_node_id(a);
        let superseded_count = self.until(
            "A watchtower records superseded settlement variant for the round",
            |_| {
                let store = tower_a.store.borrow();
                let count = store
                    .as_ref()
                    .map(|store| {
                        store
                            .get_superseded_remote_settlements(&owner_a, &channel)
                            .len()
                    })
                    .unwrap_or(0);
                Ok((count > 0).then_some(count))
            },
        )?;
        let a_state = self
            .runtime
            .channel(a, &channel)
            .context("missing A channel state")?;
        ensure!(
            a_state.tlc_state.waiting_ack && !a_state.session.superseded_settlements.is_empty(),
            "A did not retain superseded settlement while awaiting ACK"
        );
        self.coverage.hit("swarm_superseded_same_number_commitment");
        self.runtime.note(format_args!(
            "watchtower recorded superseded settlement count={superseded_count} channel={channel}"
        ));

        let commitment = self.confirm_force_close(channel, b, a)?;
        ensure!(self.runtime.chain.confirmed_spend(&funding) == Some(commitment));

        self.reveal_preimage(a, p0, pre0)?;
        self.until(
            "watchtower settles fulfilled TLC p0 on superseded round",
            |s| {
                if s.runtime.elapsed().as_millis().is_multiple_of(50) {
                    s.scan_onchain([a, b])?;
                }
                let fulfilled = s.runtime.nodes.borrow()[a]
                    .node
                    .as_ref()
                    .and_then(|node| node.store.get_invoice_status(&p0))
                    == Some(CkbInvoiceStatus::Paid)
                    && s.runtime.payment_status(b, p0) == Some(PaymentStatus::Success);
                Ok(fulfilled.then_some(()))
            },
        )?;
        ensure!(
            self.runtime.chain.commitment_spend(commitment).is_some()
                && !self.runtime.chain.commitment_settled(commitment),
            "p0 preimage claim did not leave successor commitment cell for pending p1/p2"
        );

        let max_expiry = self
            .runtime
            .channel(a, &channel)
            .context("missing A closed channel")?
            .tlc_state
            .all_tlcs()
            .filter(|tlc| tlc.payment_hash == p1 || tlc.payment_hash == p2)
            .map(|tlc| tlc.expiry)
            .max()
            .context("missing p1/p2 TLCs on A")?;
        self.advance_clock_past(max_expiry);

        let spend = self.finish_onchain_close([a, b], channel, commitment)?;
        ensure!(
            self.runtime.chain.commitment_settled(commitment),
            "chained multi-TLC timeout sweep did not settle successor commitment cell"
        );
        self.until(
            "both endpoints reconcile timed-out TLCs on superseded round",
            |s| {
                Ok(
                    (s.runtime.payment_status(a, p1) == Some(PaymentStatus::Failed)
                        && s.runtime.payment_status(b, p2) == Some(PaymentStatus::Failed))
                    .then_some(()),
                )
            },
        )?;
        ensure!(
            self.runtime.nodes.borrow()[b]
                .node
                .as_ref()
                .and_then(|node| node.store.get_invoice_status(&p1))
                != Some(CkbInvoiceStatus::Paid)
                && self.runtime.nodes.borrow()[a]
                    .node
                    .as_ref()
                    .and_then(|node| node.store.get_invoice_status(&p2))
                    != Some(CkbInvoiceStatus::Paid),
            "timed-out invoice was marked Paid"
        );
        for node in [a, b] {
            let store = self.runtime.store(node)?;
            fnn::simulation::verify_payment_hash_index(&store)
                .map_err(|error| anyhow::anyhow!("{} payment-hash index: {error}", NAMES[node]))?;
        }
        self.runtime.repair(a, b, false);
        self.until(
            "endpoints finish reestablishing sibling channels after superseded-round probe",
            |s| {
                let done = [a, b].into_iter().all(|node| {
                    s.runtime
                        .store(node)
                        .map(|store| {
                            fnn::fiber::channel::ChannelActorStateStore::get_all_channel_states(
                                &store,
                            )
                            .into_iter()
                            .all(|st| st.is_closed() || !st.reestablishing)
                        })
                        .unwrap_or(false)
                });
                Ok(done.then_some(()))
            },
        )?;
        self.coverage
            .hit("swarm_multi_tlc_chained_onchain_settlement");
        self.runtime.note(format_args!(
            "watchtower settled superseded-round commitment={commitment} spend={spend}"
        ));
        Ok(())
    }

    pub(super) fn settle_held_payment(
        &mut self,
        channel: Hash256,
        endpoints: [usize; 2],
        preimage: Hash256,
    ) -> Result<()> {
        let [payer, payee] = endpoints;
        let [from, to] = endpoints.map(|node| {
            self.runtime
                .channel(node, &channel)
                .context("missing channel state")
        });
        let from = from?;
        let to = to?;
        let funding = from
            .get_funding_transaction_outpoint()
            .context("funding output")?;
        let amount = (1_000 * 100_000_000).min(from.get_local_balance());
        ensure!(amount > 0, "no available balance for the on-chain probe");
        let expected = [
            from.get_local_balance() + u128::from(from.local_reserved_ckb_amount) - amount,
            to.get_local_balance() + u128::from(to.local_reserved_ckb_amount) + amount,
        ];
        let wallet_capacity = |node: usize, driver: &Driver| {
            driver
                .runtime
                .chain
                .watchtower_wallet_capacity(fnn::fiber::Privkey::from([(node + 1) as u8; 32]))
        };
        let shared_wallet_capacity = |driver: &Driver| {
            driver
                .runtime
                .chain
                .watchtower_wallet_capacity(fnn::fiber::Privkey::from([0x57; 32]))
        };
        let initial = endpoints.map(|node| wallet_capacity(node, self));
        let initial_shared = shared_wallet_capacity(self);
        let payment = HashAlgorithm::CkbHash.hash(preimage).into();
        let payee_key = fnn::fiber::Privkey::from([(payee + 1) as u8; 32]);
        let invoice = InvoiceBuilder::new(Currency::Fibd)
            .amount(Some(amount))
            .payment_hash(payment)
            .payee_pub_key(self.runtime.peers[payee].into())
            .expiry_time(Duration::from_secs(30 * 24 * 3600))
            .build_with_sign(|message| {
                secp256k1::SECP256K1.sign_ecdsa_recoverable(message, &payee_key.0)
            })?;
        let invoice_string = invoice.to_string();
        let mut reply = self.runtime.request(payee, |reply| {
            FiberActorCommand::AddInvoice(invoice, None, reply)
        })?;
        self.until("hold invoice recorded", |_| {
            receive(&mut reply)?.transpose().map_err(Into::into)
        })?;
        let reply = self.runtime.request(payer, |reply| {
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
        ensure!(self.reply("submit on-chain probe", reply)?.payment_hash == payment);

        let tlc_id = self.until("both nodes committed the held payment", |s| {
            let received = s.runtime.nodes.borrow()[payee]
                .node
                .as_ref()
                .and_then(|node| node.store.get_invoice_status(&payment))
                == Some(CkbInvoiceStatus::Received);
            let [from, to] = endpoints.map(|node| s.runtime.channel(node, &channel));
            let Some((from, to)) = from.zip(to) else {
                return Ok(None);
            };
            if !received || from.tlc_state.waiting_ack || to.tlc_state.waiting_ack {
                return Ok(None);
            }
            let local = from
                .tlc_state
                .all_tlcs()
                .any(|tlc| tlc.payment_hash == payment);
            Ok(local
                .then(|| {
                    to.tlc_state
                        .all_tlcs()
                        .find(|tlc| tlc.payment_hash == payment)
                        .map(|tlc| tlc.tlc_id)
                })
                .flatten())
        })?;
        self.runtime.note(format_args!(
            "in-flight TLC committed {payment} amount={amount}"
        ));

        let commitment = self.confirm_force_close(channel, payer, payee)?;
        ensure!(self.runtime.chain.confirmed_spend(&funding) == Some(commitment));
        let client_tower = self.tower(payee)?.clone();
        let server_idx = self.tower_server_index(payee);
        let server_tower = self.tower(server_idx)?.clone();
        let owner_node_id = self.tower_owner_node_id(payee);
        let tower_store = server_tower
            .store
            .borrow()
            .clone()
            .context("watchtower store unavailable")?;
        let external = client_tower.mode == TowerMode::External;
        let failures = client_tower.preimage_failures();
        if external {
            self.until(
                "external watchtowers persist the confirmed commitment snapshot",
                |s| {
                    for node in endpoints {
                        let tower = s.server_tower(node)?;
                        let store = tower.store.borrow();
                        let store = store.as_ref().context("watchtower store unavailable")?;
                        if !s.watchtower_matches_commitment_for_node(
                            store, node, &channel, commitment,
                        ) {
                            return Ok(None);
                        }
                    }
                    Ok(Some(()))
                },
            )?;
            self.drain_external_watchtowers()?;
            self.runtime.set_tower_partition(payee, false, true)?;
        }
        self.reveal_preimage(payee, payment, preimage)?;

        if external {
            self.until("external watchtower RPC fails during the partition", |_| {
                ensure!(
                    tower_store
                        .get_watch_preimage(&owner_node_id, &payment)
                        .is_none(),
                    "external watchtower received the preimage through the partition"
                );
                Ok((client_tower.preimage_failures() > failures).then_some(()))
            })?;
            drop(tower_store);
            self.runtime.note(format_args!(
                "{} external watchtower RPC create_preimage failed during partition",
                NAMES[payee]
            ));
            self.runtime.set_tower_partition(payee, false, false)?;
            // Exercise every external watchtower RPC fault & auth rejection probe + SQLite disk fault.
            // 1. DropRequest
            let hits_before = client_tower.rpc.hits();
            client_tower.rpc.set_fault(Some(TowerRpcFault::DropRequest {
                method: Some("create_preimage"),
                once: true,
            }));
            self.reveal_preimage(payee, payment, preimage)?;
            self.until("external watchtower DropRequest fault hits", |_| {
                Ok((client_tower.rpc.hits() > hits_before).then_some(()))
            })?;
            // 2. Fatal watchtower SQLite disk fault (`watchtower_disks[server_idx]`) BEFORE preimage
            // is persisted so `create_preimage` performs a genuine SQLite write -> crash & restart!
            if server_idx < self.runtime.watchtower_disks.len() {
                self.coverage.arm("watchtower_sqlite_write_io");
                let wt_disk = self.runtime.watchtower_disks[server_idx].clone();
                wt_disk.arm(crate::sqlite_vfs::DiskFault::WriteIo);
                self.reveal_preimage(payee, payment, preimage)?;
                self.until("external watchtower hits WriteIo SQLite fault", |_| {
                    Ok(wt_disk.fatal_hit().is_some().then_some(()))
                })?;
                self.coverage.record_fired("watchtower_sqlite_write_io", 1);
                self.runtime.crash_watchtower(server_idx);
                wt_disk.clear();
                self.runtime.restart_watchtower(server_idx);
                self.until(
                    "external watchtower restarts cleanly after SQLite fault",
                    |_| {
                        Ok((server_tower.actor.borrow().is_some()
                            && server_tower.store.borrow().is_some())
                        .then_some(()))
                    },
                )?;
                // Verify watch channel record persisted cleanly across SQLite crash/restart.
                let restarted_store = server_tower
                    .store
                    .borrow()
                    .clone()
                    .context("restarted tower store")?;
                ensure!(
                    restarted_store
                        .get_watch_channels_with_nodes()
                        .iter()
                        .any(|(_, ch)| ch.channel_id == channel),
                    "external watchtower lost persisted watch channel across SQLite WriteIo crash"
                );
            }
            // Refresh store handle after potential watchtower restart.
            let tower_store = server_tower
                .store
                .borrow()
                .clone()
                .context("watchtower store")?;
            // 3. AuthRejectionProbe + PartialFrameEof + DelayRequest + DropResponseAfterCommit
            //    + ConcurrentDuplicateRequest + DuplicateRequest.
            for fault in [
                TowerRpcFault::AuthRejectionProbe {
                    method: Some("create_preimage"),
                    once: true,
                },
                TowerRpcFault::PartialFrameEof {
                    method: Some("create_preimage"),
                    once: true,
                },
                TowerRpcFault::DelayRequest {
                    method: Some("create_preimage"),
                    duration: Duration::from_millis(20),
                    once: true,
                },
                TowerRpcFault::DropResponseAfterCommit {
                    method: Some("create_preimage"),
                    once: true,
                },
                TowerRpcFault::ConcurrentDuplicateRequest {
                    method: Some("create_preimage"),
                    copies: 2,
                    once: true,
                },
                TowerRpcFault::DuplicateRequest {
                    method: Some("create_preimage"),
                    copies: 2,
                    once: true,
                },
            ] {
                let is_drop_after_commit =
                    matches!(fault, TowerRpcFault::DropResponseAfterCommit { .. });
                let before_dropped = client_tower.rpc.responses_dropped();
                let before = client_tower.rpc.hits();
                client_tower.rpc.set_fault(Some(fault));
                self.reveal_preimage(payee, payment, preimage)?;
                self.until("external watchtower RPC fault hits", |_| {
                    Ok((client_tower.rpc.hits() > before).then_some(()))
                })?;
                if is_drop_after_commit {
                    for _ in 0..8 {
                        if client_tower.rpc.responses_dropped() > before_dropped {
                            break;
                        }
                        if client_tower.rpc.has_pending_fault() {
                            let retry_before = client_tower.rpc.hits();
                            self.reveal_preimage(payee, payment, preimage)?;
                            self.until(
                                "external watchtower DropResponseAfterCommit retry",
                                |_| {
                                    Ok((client_tower.rpc.responses_dropped() > before_dropped
                                        || client_tower.rpc.hits() > retry_before)
                                        .then_some(()))
                                },
                            )?;
                        } else {
                            self.until(
                                "external watchtower DropResponseAfterCommit settles",
                                |_| {
                                    Ok((client_tower.rpc.responses_dropped() > before_dropped
                                        || client_tower.rpc.has_pending_fault())
                                    .then_some(()))
                                },
                            )?;
                        }
                    }
                    ensure!(
                        client_tower.rpc.responses_dropped() > before_dropped,
                        "external watchtower DropResponseAfterCommit did not complete"
                    );
                }
            }
            self.until(
                "external watchtower persists the preimage after network & RPC fault recovery",
                |_| {
                    Ok(
                        (tower_store.get_watch_preimage(&owner_node_id, &payment)
                            == Some(preimage)
                            && client_tower.rpc.duplicates_sent() >= 2
                            && client_tower.rpc.responses_dropped() >= 1)
                            .then_some(()),
                    )
                },
            )?;
            self.runtime.note(format_args!(
                "{} external watchtower RPC & SQLite recovery verified with preimage",
                server_tower.name()
            ));
        }

        const RBF_RETRY: &str = "chaos_watchtower_rbf_retry";
        self.exercise_watchtower_faults(endpoints, payee, commitment)?;
        // Let the existing timeout test finish before rejecting a submission that reaches the pool.
        let rbf = self
            .runtime
            .chain
            .arm_watchtower_rbf_rejection(commitment)?;
        if rbf.is_some() {
            self.coverage.arm(RBF_RETRY);
        }
        // Refresh tower_store handle in case external watchtower restarted after SQLite fault.
        let tower_store = server_tower
            .store
            .borrow()
            .clone()
            .context("watchtower store")?;
        if external {
            self.runtime.crash(payee);
            let receipt = self.until(
                "external watchtower settles while the protected node is offline",
                |s| {
                    ensure!(
                        s.runtime.nodes.borrow()[payee].node.is_none(),
                        "protected node restarted before settlement"
                    );
                    if s.runtime.elapsed().as_millis().is_multiple_of(50) {
                        for node in endpoints {
                            s.watchtower_check(node)?;
                        }
                    }
                    Ok(tower_store
                        .get_onchain_tlc_settlement(&owner_node_id, &channel, tlc_id, &payment)
                        .filter(|_| s.runtime.chain.commitment_settled(commitment)))
                },
            )?;
            ensure!(
                receipt.preimage == Some(preimage),
                "external watchtower recorded the wrong preimage"
            );
            self.runtime.note(format_args!(
                "{} external watchtower settled while {} offline commitment={commitment} receipt={}",
                server_tower.name(), NAMES[payee], receipt.tx_hash,
            ));
            self.runtime.restart(payee);
            self.until("protected node and local chain observer restarted", |s| {
                Ok(s.runtime.nodes.borrow()[payee]
                    .settlement_observer
                    .is_some()
                    .then_some(()))
            })?;
        }

        let spend = self.finish_onchain_close(endpoints, channel, commitment)?;
        self.until("Fiber reconciles the on-chain payment", |s| {
            let settled = s.runtime.payment_status(payer, payment) == Some(PaymentStatus::Success)
                && s.runtime.nodes.borrow()[payee]
                    .node
                    .as_ref()
                    .and_then(|node| node.store.get_invoice_status(&payment))
                    == Some(CkbInvoiceStatus::Paid);
            Ok(settled.then_some(()))
        })?;
        let receipt = self.runtime.nodes.borrow()[payee]
            .node
            .as_ref()
            .context("recipient offline")?
            .store
            .get_onchain_tlc_settlement(&NodeId::local(), &channel, tlc_id, &payment)
            .context("watchtower did not record a settlement witness for the received TLC")?;
        ensure!(
            receipt.preimage == Some(preimage),
            "watchtower recorded the wrong preimage"
        );
        let (payer_payout, payee_payout) = if self.is_shared_external_watchtower() {
            let shared_payout = shared_wallet_capacity(self)
                .checked_sub(initial_shared)
                .context("shared watchtower wallet was not credited by settlement")?;
            let expected_total = expected[0] + expected[1];
            ensure!(
                shared_payout <= expected_total && expected_total - shared_payout < 200_000_000,
                "unexpected shared watchtower on-chain payout {shared_payout} for {expected_total} before chain fees"
            );
            (shared_payout, 0)
        } else {
            let payout = [0, 1]
                .map(|side| wallet_capacity(endpoints[side], self).checked_sub(initial[side]));
            let [Some(payer_payout), Some(payee_payout)] = payout else {
                anyhow::bail!("settlement did not credit both wallets: {payout:?}");
            };
            // The on-chain payout includes reserves and pays CKB fees; off-chain snapshots stay frozen.
            for (actual, expected) in [payer_payout, payee_payout].into_iter().zip(expected) {
                ensure!(
                    actual <= expected && expected - actual < 100_000_000,
                    "unexpected on-chain payout {actual} for {expected} before chain fees"
                );
            }
            (payer_payout, payee_payout)
        };
        if let Some(rbf) = rbf {
            ensure!(
                self.runtime.chain.commitment_settled(commitment),
                "watchtower RBF retry left a live commitment cell for {commitment}"
            );
            let rejected = rbf.verify_retry(spend)?;
            self.coverage.record_fired(RBF_RETRY, 1);
            self.coverage.hit(RBF_RETRY);
            self.runtime.note(format_args!(
                "watchtower PoolRejectedRBF (-1111) commitment={commitment} rejected={rejected} confirmed={spend}"
            ));
        }
        self.runtime.note(format_args!("watchtower settled in-flight TLC {payment} commitment={commitment} spend={spend} receipt={} payouts=[{payer_payout}, {payee_payout}]", receipt.tx_hash));
        Ok(())
    }

    fn reveal_preimage(&mut self, payee: usize, payment: Hash256, preimage: Hash256) -> Result<()> {
        let mut reply = self.runtime.request(payee, |reply| {
            FiberActorCommand::SettleInvoice(payment, preimage, reply)
        })?;
        self.until("preimage recorded after force close", |_| {
            receive(&mut reply)?.transpose().map_err(Into::into)
        })
    }

    pub(super) fn start_watchtowers(&mut self, endpoints: [usize; 2]) -> Result<()> {
        self.runtime.note(format_args!(
            "watchtower mode {:?}",
            self.tower(endpoints[0])?.mode
        ));
        for node in endpoints {
            self.tower(node)?.enabled.send_replace(true);
            self.server_tower(node)?.enabled.send_replace(true);
        }
        self.until("both watchtowers running", |s| {
            let [a, b] = endpoints;
            Ok((s.server_tower(a)?.actor.borrow().is_some()
                && s.server_tower(b)?.actor.borrow().is_some())
            .then_some(()))
        })
    }

    pub(super) fn exercise_watchtower_faults(
        &mut self,
        endpoints: [usize; 2],
        node: usize,
        commitment: Hash256,
    ) -> Result<()> {
        let server = self.tower_server_index(node);
        let tower = self.tower(server)?.clone();
        let access = &tower.access;
        let endpoint = ChainEndpoint::Watchtower;
        let first_hit = self.runtime.tower_hits[server].len();
        access.set_for(endpoint, "get_transactions", ChainFault::Offline);
        let actor = tower.actor.borrow().clone().context("watchtower offline")?;
        let mailbox = slow_mailbox(&actor.get_cell(), Duration::from_millis(20));
        self.watchtower_check(node)?;
        self.until("watchtower scan waits in the mailbox", |s| {
            ensure!(
                s.runtime.tower_hits[server].len() == first_hit,
                "scan reached the indexer while the mailbox was delayed"
            );
            Ok((mailbox.hits() == 1).then_some(()))
        })?;
        self.runtime
            .note(format_args!("{} watchtower mailbox stalled", tower.name()));
        drop(mailbox);

        self.until("watchtower blocked on the indexer", |s| {
            Ok(s.runtime.tower_hits[server][first_hit..]
                .iter()
                .any(|hit| hit.endpoint == endpoint && hit.fault == ChainFault::Offline)
                .then_some(()))
        })?;

        let link_was_up = self.runtime.link(endpoints[0], endpoints[1]);
        tower.enabled.send_replace(false);
        self.until("only the watchtower stops", |s| {
            if link_was_up {
                ensure!(
                    s.runtime.link(endpoints[0], endpoints[1]),
                    "watchtower crash affected the Fiber link"
                );
            }
            Ok(tower.actor.borrow().is_none().then_some(()))
        })?;
        access.set_for(
            endpoint,
            "send_transaction",
            ChainFault::Timeout(Duration::from_millis(15)),
        );
        tower.enabled.send_replace(true);
        self.until("watchtower restarts from persisted state", |_| {
            Ok(tower.actor.borrow().is_some().then_some(()))
        })?;

        self.until("watchtower submission times out without spending", |s| {
            ensure!(
                s.runtime.chain.commitment_spend(commitment).is_none(),
                "timed out submission spent the commitment"
            );
            if s.runtime.tower_hits[server][first_hit..]
                .iter()
                .any(|hit| hit.endpoint == endpoint && hit.request == "send_transaction")
            {
                return Ok(Some(()));
            }
            if s.runtime.elapsed().as_millis().is_multiple_of(50) {
                s.watchtower_check(node)?;
            }
            Ok(None)
        })?;
        access.set(ChainFault::Healthy);

        Ok(())
    }

    pub(super) fn finish_onchain_close(
        &mut self,
        endpoints: [usize; 2],
        channel: Hash256,
        commitment: Hash256,
    ) -> Result<Hash256> {
        let spend = self.until("watchtowers settle the commitment on both endpoints", |s| {
            if s.runtime.elapsed().as_millis().is_multiple_of(50) {
                s.scan_onchain(endpoints)?;
            }
            let done = endpoints.into_iter().all(|node| {
                s.runtime.channel(node, &channel).is_some_and(|state| {
                    matches!(state.state, ChannelState::Closed(_))
                        && !state.is_waiting_onchain_settlement()
                })
            });
            Ok(done
                .then(|| s.runtime.chain.commitment_spend(commitment))
                .flatten())
        })?;
        self.runtime.note(format_args!("watchtowers completed settlement channel={channel} commitment={commitment} spend={spend}"));
        Ok(spend)
    }

    pub(super) fn scan_onchain(&self, nodes: impl IntoIterator<Item = usize>) -> Result<()> {
        for node in nodes {
            let tower = self.server_tower(node)?;
            if let Some(actor) = tower.actor.borrow().as_ref() {
                crate::host::send(actor, WatchtowerMessage::PeriodicCheck)?;
            }
            if self.runtime.node_available(node) {
                let slots = self.runtime.nodes.borrow();
                let slot = &slots[node];
                if let Some(observer) = &slot.settlement_observer {
                    crate::host::send(observer, WatchtowerMessage::PeriodicCheck)?;
                }
                let actor = &slot.node.as_ref().expect("available node").actor;
                crate::host::send(
                    actor,
                    NetworkActorMessage::new_command(FiberActorCommand::CheckChannelsShutdown),
                )?;
            }
        }
        Ok(())
    }

    pub(super) fn is_shared_external_watchtower(&self) -> bool {
        self.runtime.watchtowers.as_ref().is_some_and(|towers| {
            towers.len() > 1
                && towers[0].mode == TowerMode::External
                && self.runtime.watchtower_disks.len() == 1
        })
    }

    pub(super) fn tower_server_index(&self, node: usize) -> usize {
        if self.is_shared_external_watchtower() {
            0
        } else {
            node
        }
    }

    pub(super) fn tower_owner_node_id(&self, node: usize) -> NodeId {
        if self.is_shared_external_watchtower() {
            NodeId::from_bytes(vec![node as u8 + 1])
        } else {
            NodeId::local()
        }
    }

    pub(super) fn server_tower(&self, node: usize) -> Result<&Tower> {
        self.tower(self.tower_server_index(node))
    }

    pub(super) fn watchtower_matches_commitment_for_node(
        &self,
        store: &fnn::store::Store,
        node: usize,
        channel_id: &Hash256,
        commitment: Hash256,
    ) -> bool {
        if !self.is_shared_external_watchtower() {
            return self
                .runtime
                .chain
                .watchtower_matches_commitment(store, channel_id, commitment);
        }
        let Some(lock) = self
            .runtime
            .chain
            .confirmed_transaction(commitment)
            .and_then(|tx| tx.output(0))
            .map(|output| output.lock())
        else {
            return false;
        };
        let owner = self.tower_owner_node_id(node);
        let Some((_, channel)) = store
            .get_watch_channels_with_nodes()
            .into_iter()
            .find(|(id, ch)| *id == owner && ch.channel_id == *channel_id)
        else {
            return false;
        };
        let superseded = store.get_superseded_remote_settlements(&owner, channel_id);
        fnn::fiber::onchain_tlc_reconcile::verify_and_select_settlement_data_with_superseded(
            &channel,
            &superseded,
            &lock,
        )
        .is_some()
    }

    pub(super) fn tower(&self, node: usize) -> Result<&Tower> {
        Ok(&self
            .runtime
            .watchtowers
            .as_ref()
            .context("watchtower controls")?[node])
    }

    pub(super) fn watchtower_check(&self, node: usize) -> Result<()> {
        let tower = self.server_tower(node)?;
        let actor = tower.actor.borrow();
        crate::host::send(
            actor.as_ref().context("watchtower offline")?,
            WatchtowerMessage::PeriodicCheck,
        )
    }

    /// Submit a valid non-terminal CKB settlement transaction on behalf of `closer` (who broadcast
    /// its own local commitment tx `commitment`) that settles `closer`'s balance slot (`0xFE`)
    /// FIRST while leaving all pending HTLCs unexpired in the successor commitment cell.
    ///
    /// Returns `(successor_tx_hash, successor_witness_body)` where `successor_witness_body` is the
    /// post-update settlement witness body (with `0xFE` zeroed and `pending_htlcs` intact).
    pub(super) fn submit_counterparty_early_balance_sweep(
        &mut self,
        channel: Hash256,
        closer: usize,
        commitment: Hash256,
    ) -> Result<(Hash256, Vec<u8>)> {
        use ckb_types::core::{Capacity, TransactionBuilder};
        use ckb_types::packed::{Bytes, CellInput, CellOutput, OutPoint};
        use ckb_types::prelude::*;
        use fnn::ckb::contracts::{get_cell_deps_sync, get_script_by_contract, Contract};
        use fnn::fiber::channel::XUDT_COMPATIBLE_WITNESS;
        use fnn::fiber_types::settlement_data_to_witness;
        use fnn::utils::tx::compute_tx_message;

        let commitment_tx = self
            .runtime
            .chain
            .confirmed_transaction(commitment)
            .context("confirmed commitment tx missing")?;
        let commitment_output = commitment_tx
            .output(0)
            .context("commitment tx missing output 0")?;
        let commitment_outpoint = OutPoint::new(commitment.into(), 0);
        let lock_args = commitment_output.lock().args().raw_data();
        ensure!(
            lock_args.len() >= 58,
            "unexpected commitment lock args len {}",
            lock_args.len()
        );
        let delay_epoch_since = u64::from_le_bytes(lock_args[20..28].try_into().unwrap());
        let old_capacity: u64 = commitment_output.capacity().unpack();

        let closer_store = self
            .server_tower(closer)?
            .store
            .borrow()
            .clone()
            .context("closer watchtower store")?;
        let closer_owner = self.tower_owner_node_id(closer);
        let ch_data = closer_store
            .get_watch_channel(&closer_owner, &channel)
            .context("closer watch channel missing")?;
        let settlement_data = &ch_data.local_settlement_data;
        let closer_key = ch_data
            .local_settlement_key
            .clone()
            .context("closer local_settlement_key missing")?;
        let base_witness = settlement_data_to_witness(
            settlement_data,
            false,
            ch_data.local_settlement_pubkey(),
            ch_data.remote_settlement_key,
        );
        ensure!(
            HashAlgorithm::CkbHash.hash(&base_witness)[0..20] == lock_args[36..56],
            "initial settlement witness hash does not match commitment lock args"
        );
        // Parse the trailing 72 bytes of `base_witness`:
        //   remote_pubkey_hash (20) | remote_amount (16) | local_pubkey_hash (20) | local_amount (16)
        // For `for_remote = false`, `0xFE` settles the `remote` slot (closer's own balance).
        ensure!(
            base_witness.len() >= 73,
            "settlement witness too short: {}",
            base_witness.len()
        );
        let tail_start = base_witness.len() - 72;
        let closer_amount = u128::from_le_bytes(
            base_witness[tail_start + 20..tail_start + 36]
                .try_into()
                .unwrap(),
        );
        let closer_amount_u64 = u64::try_from(closer_amount).context("closer_amount u64")?;
        let mut updated_witness = base_witness.clone();
        // Zero out 0xFE slot (remote_pubkey_hash + remote_amount).
        updated_witness[tail_start..tail_start + 36].fill(0);
        let new_script_hash_full = HashAlgorithm::CkbHash.hash(&updated_witness);
        let new_script_hash = &new_script_hash_full[0..20];

        let mut new_lock_args = lock_args[0..36].to_vec();
        new_lock_args.extend_from_slice(new_script_hash);
        new_lock_args.push(0x01);
        new_lock_args.push(lock_args[57]);
        let new_commitment_lock = commitment_output
            .lock()
            .as_builder()
            .args(new_lock_args.pack())
            .build();
        let new_capacity = old_capacity
            .checked_sub(closer_amount_u64)
            .context("commitment capacity underflow on early balance sweep")?;
        let new_commitment_output = CellOutput::new_builder()
            .lock(new_commitment_lock)
            .capacity(Capacity::shannons(new_capacity).pack())
            .build();

        let fee: u64 = 100_000;
        let payout_lock = get_script_by_contract(
            Contract::Secp256k1Lock,
            &HashAlgorithm::CkbHash.hash(ch_data.local_settlement_pubkey().serialize())[0..20],
        );
        let payout_output = CellOutput::new_builder()
            .lock(payout_lock)
            .capacity(Capacity::shannons(closer_amount_u64 - fee).pack())
            .build();

        let unsigned_tx = TransactionBuilder::default()
            .cell_deps(get_cell_deps_sync(vec![Contract::CommitmentLock], &None)?)
            .input(
                CellInput::new_builder()
                    .previous_output(commitment_outpoint)
                    .since(delay_epoch_since)
                    .build(),
            )
            .output(new_commitment_output)
            .output_data(Bytes::default())
            .output(payout_output)
            .output_data(Bytes::default())
            .build();

        let msg = secp256k1::Message::from_digest(compute_tx_message(&unsigned_tx));
        let (rec_id, sig_data) = secp256k1::SECP256K1
            .sign_ecdsa_recoverable(&msg, &closer_key.0)
            .serialize_compact();
        let mut sig_bytes = [0u8; 65];
        sig_bytes[0..64].copy_from_slice(&sig_data);
        sig_bytes[64] = i32::from(rec_id) as u8;

        let mut witness_bytes = Vec::new();
        witness_bytes.extend_from_slice(&XUDT_COMPATIBLE_WITNESS);
        witness_bytes.push(1u8); // unlock_count = 1
        witness_bytes.extend_from_slice(&base_witness);
        witness_bytes.push(0xFEu8); // unlock_type = 0xFE (closer's balance slot)
        witness_bytes.push(0u8); // with_preimage = false
        witness_bytes.extend_from_slice(&sig_bytes);

        let signed_tx = unsigned_tx
            .as_advanced_builder()
            .witness(witness_bytes.pack())
            .build();
        let tx_hash = self.runtime.chain.submit_raw_transaction(signed_tx)?;
        self.runtime.note(format_args!(
            "chaos early counterparty balance sweep tx={tx_hash} (0xFE settled, pending_htlcs intact)"
        ));
        Ok((tx_hash, updated_witness))
    }

    /// Submit a valid terminal CKB settlement transaction (no successor commitment output) that
    /// combines `payee`'s balance unlock (`0xFF`) and HTLC 0 preimage unlock (`0x00`) in a single
    /// `SettlementWitness` with `unlock_count = 2`.
    ///
    /// When `balance_first` is `true`, emits `[0xFF, htlc(0, preimage)]` (Order A).
    /// When `balance_first` is `false`, emits `[htlc(0, preimage), 0xFF]` (Order B).
    pub(super) fn submit_combined_terminal_settlement(
        &mut self,
        channel: Hash256,
        payee: usize,
        parent_tx_hash: Hash256,
        parent_witness_body: &[u8],
        preimage: Hash256,
        balance_first: bool,
    ) -> Result<Hash256> {
        use ckb_types::core::{Capacity, TransactionBuilder};
        use ckb_types::packed::{Bytes, CellInput, CellOutput, OutPoint};
        use ckb_types::prelude::*;
        use fnn::ckb::contracts::{get_cell_deps_sync, get_script_by_contract, Contract};
        use fnn::fiber::channel::XUDT_COMPATIBLE_WITNESS;
        use fnn::utils::tx::compute_tx_message;

        let parent_tx = self
            .runtime
            .chain
            .confirmed_transaction(parent_tx_hash)
            .context("confirmed parent settlement tx missing")?;
        let parent_output = parent_tx
            .output(0)
            .context("parent settlement tx missing successor commitment output 0")?;
        let parent_outpoint = OutPoint::new(parent_tx_hash.into(), 0);
        let old_capacity: u64 = parent_output.capacity().unpack();

        let payee_store = self
            .server_tower(payee)?
            .store
            .borrow()
            .clone()
            .context("payee watchtower store")?;
        let payee_owner = self.tower_owner_node_id(payee);
        let ch_data = payee_store
            .get_watch_channel(&payee_owner, &channel)
            .context("payee watch channel missing")?;
        let balance_key = ch_data
            .local_settlement_key
            .clone()
            .context("payee local_settlement_key missing")?;
        let htlc_key = ch_data
            .remote_settlement_data
            .tlcs
            .first()
            .and_then(|tlc| tlc.local_key.clone())
            .context("payee HTLC 0 local_key missing")?;
        let tail_start = parent_witness_body.len() - 72;
        let balance_pkh = HashAlgorithm::CkbHash.hash(balance_key.pubkey().serialize());
        ensure!(
            balance_pkh[0..20] == parent_witness_body[tail_start + 36..tail_start + 56],
            "WT-02 helper: balance_key pubkey hash mismatch"
        );
        let htlc_pkh = HashAlgorithm::CkbHash.hash(htlc_key.pubkey().serialize());
        // HTLC 0 layout inside parent_witness_body (after 1B count):
        // 1B type | 16B amount | 32B payment_hash | 20B remote_htlc_pkh | 20B local_htlc_pkh | 8B expiry
        let htlc_remote_pkh = &parent_witness_body[1 + 49..1 + 69];
        let htlc_local_pkh = &parent_witness_body[1 + 69..1 + 89];
        ensure!(
            htlc_pkh[0..20] == *htlc_local_pkh || htlc_pkh[0..20] == *htlc_remote_pkh,
            "WT-02 helper: htlc_key pubkey hash mismatch"
        );

        let fee: u64 = 100_000;
        let htlc_amount = u128::from_le_bytes(parent_witness_body[2..18].try_into().unwrap());
        let htlc_amount_u64 = u64::try_from(htlc_amount).context("htlc_amount u64")?;
        let balance_payout_u64 = old_capacity
            .checked_sub(htlc_amount_u64 + fee)
            .context("terminal balance payout underflow")?;
        let payout_lock = get_script_by_contract(
            Contract::Secp256k1Lock,
            &HashAlgorithm::CkbHash.hash(ch_data.local_settlement_pubkey().serialize())[0..20],
        );
        let balance_output = CellOutput::new_builder()
            .lock(payout_lock.clone())
            .capacity(Capacity::shannons(balance_payout_u64).pack())
            .build();
        let htlc_output = CellOutput::new_builder()
            .lock(payout_lock)
            .capacity(Capacity::shannons(htlc_amount_u64).pack())
            .build();

        // Terminal transaction: no successor commitment output!
        let (out0, out1) = if balance_first {
            (balance_output, htlc_output)
        } else {
            (htlc_output, balance_output)
        };
        let unsigned_tx = TransactionBuilder::default()
            .cell_deps(get_cell_deps_sync(vec![Contract::CommitmentLock], &None)?)
            .input(
                CellInput::new_builder()
                    .previous_output(parent_outpoint)
                    .since(0u64)
                    .build(),
            )
            .output(out0)
            .output_data(Bytes::default())
            .output(out1)
            .output_data(Bytes::default())
            .build();

        let sign = |key: &fnn::fiber::Privkey| -> [u8; 65] {
            let msg = secp256k1::Message::from_digest(compute_tx_message(&unsigned_tx));
            let (rec_id, sig_data) = secp256k1::SECP256K1
                .sign_ecdsa_recoverable(&msg, &key.0)
                .serialize_compact();
            let mut sig = [0u8; 65];
            sig[0..64].copy_from_slice(&sig_data);
            sig[64] = i32::from(rec_id) as u8;
            sig
        };
        let balance_sig = sign(&balance_key);
        let htlc_sig = sign(&htlc_key);

        let mut balance_unlock = Vec::with_capacity(67);
        balance_unlock.push(0xFFu8);
        balance_unlock.push(0u8);
        balance_unlock.extend_from_slice(&balance_sig);

        let mut htlc_unlock = Vec::with_capacity(99);
        htlc_unlock.push(0x00u8);
        htlc_unlock.push(1u8);
        htlc_unlock.extend_from_slice(&htlc_sig);
        htlc_unlock.extend_from_slice(preimage.as_ref());

        let mut witness_bytes = Vec::new();
        witness_bytes.extend_from_slice(&XUDT_COMPATIBLE_WITNESS);
        witness_bytes.push(2u8); // unlock_count = 2
        witness_bytes.extend_from_slice(parent_witness_body);
        if balance_first {
            witness_bytes.extend_from_slice(&balance_unlock);
            witness_bytes.extend_from_slice(&htlc_unlock);
        } else {
            witness_bytes.extend_from_slice(&htlc_unlock);
            witness_bytes.extend_from_slice(&balance_unlock);
        }

        let signed_tx = unsigned_tx
            .as_advanced_builder()
            .witness(witness_bytes.pack())
            .build();
        let tx_hash = self.runtime.chain.submit_raw_transaction(signed_tx)?;
        self.runtime.note(format_args!(
            "chaos combined terminal settlement tx={tx_hash} balance_first={balance_first}"
        ));
        Ok(tx_hash)
    }

    /// Construct and submit a structurally mutated, contract-valid combined terminal
    /// settlement transaction (re-signed with the counterparty's keys and gated through
    /// real CKB `commitment-lock` + `secp256k1` RISC-V script verification).
    ///
    /// Applies probabilistic non-standard mutations that honest Fiber nodes never emit:
    /// - `shift_input`: prepends a funded adversary `Secp256k1Lock` input at `input[0]`
    ///   so the watched commitment cell moves to `input[1]` and its witness to `witnesses[1]`;
    /// - `extra_output_data`: attaches non-empty `outputs_data` to CKB payout outputs;
    /// - `balance_first`: permutes both `SettlementWitness.unlocks` and payout output order;
    /// - `extra_trailing_witness`: appends an extra witness beyond `inputs.len()`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn submit_mutated_combined_terminal_settlement(
        &mut self,
        channel: Hash256,
        payee: usize,
        parent_tx_hash: Hash256,
        parent_witness_body: &[u8],
        preimage: Hash256,
        rng: &mut impl rand::Rng,
    ) -> Result<Hash256> {
        use ckb_types::bytes::Bytes as CkbBytes;
        use ckb_types::core::{Capacity, TransactionBuilder};
        use ckb_types::packed::{Bytes, CellInput, CellOutput, OutPoint, WitnessArgs};
        use ckb_types::prelude::*;
        use fnn::ckb::contracts::{get_cell_deps_sync, get_script_by_contract, Contract};
        use fnn::fiber::channel::XUDT_COMPATIBLE_WITNESS;
        use fnn::utils::tx::compute_tx_message;

        let parent_tx = self
            .runtime
            .chain
            .confirmed_transaction(parent_tx_hash)
            .context("confirmed parent settlement tx missing")?;
        let parent_output = parent_tx
            .output(0)
            .context("parent settlement tx missing successor commitment output 0")?;
        let parent_outpoint = OutPoint::new(parent_tx_hash.into(), 0);
        let old_capacity: u64 = parent_output.capacity().unpack();

        let payee_store = self
            .server_tower(payee)?
            .store
            .borrow()
            .clone()
            .context("payee watchtower store")?;
        let payee_owner = self.tower_owner_node_id(payee);
        let ch_data = payee_store
            .get_watch_channel(&payee_owner, &channel)
            .context("payee watch channel missing")?;
        let balance_key = ch_data
            .local_settlement_key
            .clone()
            .context("payee local_settlement_key missing")?;
        let htlc_key = ch_data
            .remote_settlement_data
            .tlcs
            .first()
            .and_then(|tlc| tlc.local_key.clone())
            .context("payee HTLC 0 local_key missing")?;
        let _htlc_pkh = HashAlgorithm::CkbHash.hash(htlc_key.pubkey().serialize());

        let fee: u64 = 100_000;
        let htlc_amount = u128::from_le_bytes(parent_witness_body[2..18].try_into().unwrap());
        let htlc_amount_u64 = u64::try_from(htlc_amount).context("htlc_amount u64")?;
        let balance_payout_u64 = old_capacity
            .checked_sub(htlc_amount_u64 + fee)
            .context("terminal balance payout underflow")?;

        let shift_input = rng.random_bool(0.7);
        let extra_output_data = rng.random_bool(0.7);
        let balance_first = rng.random_bool(0.5);
        let extra_trailing_witness = rng.random_bool(0.5);

        let payout_lock = get_script_by_contract(
            Contract::Secp256k1Lock,
            &HashAlgorithm::CkbHash.hash(ch_data.local_settlement_pubkey().serialize())[0..20],
        );
        let balance_output = CellOutput::new_builder()
            .lock(payout_lock.clone())
            .capacity(Capacity::shannons(balance_payout_u64).pack())
            .build();
        let htlc_output = CellOutput::new_builder()
            .lock(payout_lock)
            .capacity(Capacity::shannons(htlc_amount_u64).pack())
            .build();
        let data0: Bytes = if extra_output_data {
            CkbBytes::from_static(b"mutator-payout-0").pack()
        } else {
            Bytes::default()
        };
        let data1: Bytes = if extra_output_data {
            CkbBytes::from_static(b"mutator-payout-1").pack()
        } else {
            Bytes::default()
        };
        let (out0, out1) = if balance_first {
            (balance_output, htlc_output)
        } else {
            (htlc_output, balance_output)
        };

        let mut contracts = vec![Contract::CommitmentLock];
        let mut builder = TransactionBuilder::default();
        let mut adv_change_output = None;
        if shift_input {
            contracts.push(Contract::Secp256k1Lock);
            let (adv_outpoint, adv_cap) = self
                .runtime
                .chain
                .take_or_mint_adversary_cell(100 * 100_000_000);
            let change_cap = adv_cap.saturating_sub(fee);
            adv_change_output = Some(
                CellOutput::new_builder()
                    .lock(crate::tx_mutator::adversary_lock_script())
                    .capacity(Capacity::shannons(change_cap).pack())
                    .build(),
            );
            builder = builder.input(
                CellInput::new_builder()
                    .previous_output(adv_outpoint)
                    .since(0u64)
                    .build(),
            );
        }
        builder = builder
            .cell_deps(get_cell_deps_sync(contracts, &None)?)
            .input(
                CellInput::new_builder()
                    .previous_output(parent_outpoint)
                    .since(0u64)
                    .build(),
            )
            .output(out0)
            .output_data(data0)
            .output(out1)
            .output_data(data1);
        if let Some(change) = adv_change_output {
            builder = builder.output(change).output_data(Bytes::default());
        }
        let unsigned_tx = builder.build();

        let sign = |key: &fnn::fiber::Privkey| -> [u8; 65] {
            let msg = secp256k1::Message::from_digest(compute_tx_message(&unsigned_tx));
            let (rec_id, sig_data) = secp256k1::SECP256K1
                .sign_ecdsa_recoverable(&msg, &key.0)
                .serialize_compact();
            let mut sig = [0u8; 65];
            sig[0..64].copy_from_slice(&sig_data);
            sig[64] = i32::from(rec_id) as u8;
            sig
        };
        let balance_sig = sign(&balance_key);
        let htlc_sig = sign(&htlc_key);

        let mut balance_unlock = Vec::with_capacity(67);
        balance_unlock.push(0xFFu8);
        balance_unlock.push(0u8);
        balance_unlock.extend_from_slice(&balance_sig);

        let mut htlc_unlock = Vec::with_capacity(99);
        htlc_unlock.push(0x00u8);
        htlc_unlock.push(1u8);
        htlc_unlock.extend_from_slice(&htlc_sig);
        htlc_unlock.extend_from_slice(preimage.as_ref());

        let mut witness_bytes = Vec::new();
        witness_bytes.extend_from_slice(&XUDT_COMPATIBLE_WITNESS);
        witness_bytes.push(2u8);
        witness_bytes.extend_from_slice(parent_witness_body);
        // `commitment-lock` requires unlock types in strictly ascending order (0x00 before 0xFF);
        // `balance_first` still permutes the payout output ordering `(out0, out1)` above.
        witness_bytes.extend_from_slice(&htlc_unlock);
        witness_bytes.extend_from_slice(&balance_unlock);

        let mut witnesses = Vec::new();
        if shift_input {
            let placeholder = WitnessArgs::new_builder()
                .lock(Some(CkbBytes::from(vec![0u8; 65])).pack())
                .build();
            witnesses.push(placeholder.as_bytes().pack());
        }
        witnesses.push(witness_bytes.pack());
        if extra_trailing_witness {
            witnesses.push(CkbBytes::from_static(b"mutator-trailing-witness").pack());
        }

        let mut signed_tx = unsigned_tx
            .as_advanced_builder()
            .set_witnesses(witnesses)
            .build();
        if shift_input {
            let adv_key = crate::tx_mutator::adversary_privkey();
            signed_tx = crate::tx_mutator::sign_secp256k1_group(signed_tx, &[0], &adv_key)
                .context("sign prepended adversary input[0]")?;
        }
        let tx_hash: Hash256 = signed_tx.hash().into();
        let res = self.runtime.chain.submit_tx_raw(signed_tx);
        self.runtime.chain.tx_mutator().record_external_mutation(
            if shift_input {
                "mutated_terminal_shifted_input1"
            } else {
                "mutated_terminal_nonstandard_outputs"
            },
            res.is_ok(),
        );
        res.map_err(|err| anyhow::anyhow!("submit mutated combined terminal tx: {err}"))?;
        self.runtime.note(format_args!(
            "chaos mutated combined terminal settlement tx={tx_hash} shift_input={shift_input} extra_data={extra_output_data} balance_first={balance_first} extra_witness={extra_trailing_witness}"
        ));
        Ok(tx_hash)
    }

    /// Helper: open a channel, commit a held HTLC from node 0 to node 1, and force-close from 0.
    fn setup_held_force_close_channel(
        &mut self,
        preimage: Hash256,
    ) -> Result<(Hash256, Hash256, fnn::fiber::TLCId, Hash256)> {
        let [payer, payee] = [0usize, 1usize];
        let channel = self.open_channel()?;
        let from = self
            .runtime
            .channel(payer, &channel)
            .context("missing payer channel state")?;
        let funding = from
            .get_funding_transaction_outpoint()
            .context("funding outpoint")?;
        let amount = (1_000 * 100_000_000).min(from.get_local_balance());
        ensure!(amount > 0, "no available balance for held payment");
        let payment: Hash256 = HashAlgorithm::CkbHash.hash(preimage).into();
        let payee_key = fnn::fiber::Privkey::from([(payee + 1) as u8; 32]);
        let invoice = InvoiceBuilder::new(Currency::Fibd)
            .amount(Some(amount))
            .payment_hash(payment)
            .payee_pub_key(self.runtime.peers[payee].into())
            .expiry_time(Duration::from_secs(30 * 24 * 3600))
            .build_with_sign(|message| {
                secp256k1::SECP256K1.sign_ecdsa_recoverable(message, &payee_key.0)
            })?;
        let invoice_string = invoice.to_string();
        let mut reply = self.runtime.request(payee, |reply| {
            FiberActorCommand::AddInvoice(invoice, None, reply)
        })?;
        self.until("hold invoice recorded", |_| {
            receive(&mut reply)?.transpose().map_err(Into::into)
        })?;
        let reply = self.runtime.request(payer, |reply| {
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
        ensure!(self.reply("submit held payment", reply)?.payment_hash == payment);

        let tlc_id = self.until("both nodes committed held payment", |s| {
            let received = s.runtime.nodes.borrow()[payee]
                .node
                .as_ref()
                .and_then(|node| node.store.get_invoice_status(&payment))
                == Some(CkbInvoiceStatus::Received);
            let [f, t] = [payer, payee].map(|node| s.runtime.channel(node, &channel));
            let Some((f, t)) = f.zip(t) else {
                return Ok(None);
            };
            if !received || f.tlc_state.waiting_ack || t.tlc_state.waiting_ack {
                return Ok(None);
            }
            let found = t
                .tlc_state
                .all_tlcs()
                .find(|tlc| tlc.payment_hash == payment)
                .map(|tlc| tlc.tlc_id);
            Ok(found)
        })?;

        let commitment = self.confirm_force_close(channel, payer, payee)?;
        ensure!(self.runtime.chain.confirmed_spend(&funding) == Some(commitment));
        Ok((channel, payment, tlc_id, commitment))
    }

    /// WT-01 regression: Counterparty settles its own balance slot (`0xFE`) first while an
    /// unexpired HTLC remains in `pending_htlcs`. Watchtower must NOT enter `two_parties_all_settled`
    /// terminal balance sweep; it must claim the HTLC with the preimage first, then sweep balance.
    pub(super) fn watchtower_terminal_sweep_pending_htlc(&mut self) -> Result<()> {
        self.start_watchtowers([0, 1])?;
        let preimage = Hash256::from([0xA1; 32]);
        let (channel, payment, tlc_id, commitment) =
            self.setup_held_force_close_channel(preimage)?;

        // Advance past commitment delay_epoch (~2 epochs = 100ms in sim clock), staying well
        // before the 24h HTLC expiry.
        self.advance_clock_by(10_000);
        // Counterparty (node 0) settles its own balance slot 0xFE first, leaving HTLC 0 pending.
        let (early_sweep_tx, _updated_witness) =
            self.submit_counterparty_early_balance_sweep(channel, 0, commitment)?;

        // Now reveal the preimage on node 1 (payee). Node 1's watchtower must claim HTLC 0 with
        // the preimage (NOT loop on an invalid terminal balance sweep!).
        self.reveal_preimage(1, payment, preimage)?;
        self.until(
            "WT-01: watchtower claims pending HTLC with preimage after counterparty early balance sweep",
            |s| {
                if s.runtime.elapsed().as_millis().is_multiple_of(50) {
                    s.scan_onchain([0, 1])?;
                }
                let settled = s.runtime.chain.commitment_settled(commitment);
                let paid = s.runtime.nodes.borrow()[1]
                    .node
                    .as_ref()
                    .and_then(|node| node.store.get_invoice_status(&payment))
                    == Some(CkbInvoiceStatus::Paid);
                let payer_ok = s.runtime.payment_status(0, payment) == Some(PaymentStatus::Success);
                Ok((settled && paid && payer_ok).then_some(()))
            },
        )?;
        let receipt = self.runtime.nodes.borrow()[1]
            .node
            .as_ref()
            .context("payee offline")?
            .store
            .get_onchain_tlc_settlement(&NodeId::local(), &channel, tlc_id, &payment)
            .context("missing on-chain TLC settlement receipt")?;
        ensure!(
            receipt.preimage == Some(preimage),
            "WT-01: expected preimage {preimage} in settlement receipt, got {:?}",
            receipt.preimage
        );
        self.runtime.note(format_args!(
            "WT-01 verified: early_sweep={early_sweep_tx} settled HTLC with preimage={preimage}"
        ));
        Ok(())
    }

    /// WT-02 regression: Counterparty submits a real CKB-VM-valid combined terminal settlement
    /// transaction with `unlock_count = 2` (`[0x00(preimage), 0xFF]`, no successor commitment
    /// output). Watchtower's `reconcile_settlement_witness` must preserve `preimage: Some(P)`
    /// and persist `watch_preimage` so the payer reconciles the payment to `Success`.
    pub(super) fn watchtower_combined_terminal_witness(&mut self) -> Result<()> {
        self.start_watchtowers([0, 1])?;
        let preimage = Hash256::from([0xB1; 32]);
        let (channel, payment, _payee_tlc_id, commitment) =
            self.setup_held_force_close_channel(preimage)?;
        let payer_tlc_id = self
            .runtime
            .channel(0, &channel)
            .context("payer channel missing")?
            .tlc_state
            .all_tlcs()
            .find(|tlc| tlc.payment_hash == payment)
            .map(|tlc| tlc.tlc_id)
            .context("payer offered TLC missing")?;

        // Pause watchtowers while crafting the exact two-step on-chain sequence.
        self.tower(0)?.enabled.send_replace(false);
        self.tower(1)?.enabled.send_replace(false);
        self.advance_clock_by(10_000);

        // Step 1: Node 0 settles its balance slot 0xFE (non-terminal).
        let (step1_tx, updated_witness) =
            self.submit_counterparty_early_balance_sweep(channel, 0, commitment)?;
        // Step 2: Node 1 settles BOTH HTLC 0 (with preimage) AND its balance slot 0xFF in a
        // single terminal tx (no successor commitment output).
        let terminal_tx = self.submit_combined_terminal_settlement(
            channel,
            1,
            step1_tx,
            &updated_witness,
            preimage,
            false,
        )?;

        // Re-enable watchtowers so node 0 observes and reconciles the terminal tx.
        self.tower(0)?.enabled.send_replace(true);
        self.tower(1)?.enabled.send_replace(true);
        self.until("WT-02: watchtowers restarted", |s| {
            Ok(
                (s.tower(0)?.actor.borrow().is_some() && s.tower(1)?.actor.borrow().is_some())
                    .then_some(()),
            )
        })?;

        // Wait for node 0 to observe the terminal settlement and record the TLC settlement.
        let receipt = self.until(
            "WT-02: payer watchtower reconciles combined terminal settlement",
            |s| {
                if s.runtime.elapsed().as_millis().is_multiple_of(50) {
                    s.scan_onchain([0, 1])?;
                }
                let store = s.runtime.nodes.borrow()[0]
                    .node
                    .as_ref()
                    .context("payer offline")?
                    .store
                    .clone();
                Ok(store.get_onchain_tlc_settlement(
                    &NodeId::local(),
                    &channel,
                    payer_tlc_id,
                    &payment,
                ))
            },
        )?;
        ensure!(
            receipt.preimage == Some(preimage),
            "WT-02: reconcile_settlement_witness dropped/overwrote preimage! expected Some({preimage}), got {:?}",
            receipt.preimage
        );
        let watched_preimage = self.runtime.nodes.borrow()[0]
            .node
            .as_ref()
            .context("payer offline")?
            .store
            .get_watch_preimage(&NodeId::local(), &payment);
        ensure!(
            watched_preimage == Some(preimage),
            "WT-02: watchtower did not persist watch_preimage! got {:?}",
            watched_preimage
        );
        self.until("WT-02: payer payment reconciles to Success", |s| {
            if s.runtime.elapsed().as_millis().is_multiple_of(50) {
                s.scan_onchain([0, 1])?;
            }
            Ok(
                (s.runtime.payment_status(0, payment) == Some(PaymentStatus::Success))
                    .then_some(()),
            )
        })?;
        self.runtime.note(format_args!(
            "WT-02 verified combined terminal_tx={terminal_tx} preimage={preimage}"
        ));
        Ok(())
    }

    /// Regression for amountless (`amount: None`) manual (`AddInvoice`) MPP invoice with a partial
    /// shard on a force-closed channel awaiting on-chain settlement:
    /// `SettleTlcSetCommand` must NOT compare against `invoice.amount().unwrap_or(0)` and falsely
    /// transition `Open -> Received` on a partial set; it must stay `Open` (rejecting
    /// `SettleInvoice`) until the remaining shard arrives, after which it transitions to
    /// `Received` and settles cleanly both off-chain and on-chain.
    pub(super) fn amountless_mpp_partial_onchain(&mut self) -> Result<()> {
        use fnn::fiber::channel::ChannelActorStateStore;
        use fnn::fiber::config::MILLI_SECONDS_PER_EPOCH;
        use fnn::fiber::payment::SendPaymentCommand;
        use fnn::fiber::Privkey;
        use fnn::invoice::PreimageStore;

        use crate::host::{FrameKindFilter, FrameMatcher};

        self.start_watchtowers([0, 1])?;
        let cap = 600 * 100_000_000u128;
        let ch1 = self.public_edge(0, 1, cap, 0)?.channel;
        let ch2 = self.public_edge(0, 1, cap, 0)?.channel;

        let preimage = Hash256::from([0xA7; 32]);
        let payment_hash: Hash256 = HashAlgorithm::CkbHash.hash(preimage).into();
        let payment_secret = Hash256::from([0x7A; 32]);
        let total_amount = 1_000 * 100_000_000u128;

        let payee_key = Privkey::from([2u8; 32]);
        let invoice = InvoiceBuilder::new(Currency::Fibd)
            .amount(None)
            .payment_hash(payment_hash)
            .payment_secret(payment_secret)
            .allow_mpp(true)
            .payee_pub_key(self.runtime.peers[1].into())
            .build_with_sign(|msg| {
                secp256k1::SECP256K1.sign_ecdsa_recoverable(msg, &payee_key.0)
            })?;
        ensure!(
            invoice.amount().is_none(),
            "regression requires an amountless invoice"
        );
        let invoice_str = invoice.to_string();
        let mut add_reply = self.runtime.request(1, |reply| {
            FiberActorCommand::AddInvoice(invoice, None, reply)
        })?;
        self.until("Node 1 registers amountless manual MPP invoice", |_| {
            receive(&mut add_reply)?.transpose().map_err(Into::into)
        })?;

        // Hold back AddTlc on ch2 so only the partial shard on ch1 commits first.
        let bh_ch2 = Fault::BlackholePeer {
            from: 0,
            to: 1,
            matcher: FrameMatcher::channel(FrameKindFilter::AddTlc, ch2),
        }
        .inject(&mut self.runtime)?;

        let sent = self.pay(
            0,
            SendPaymentCommand {
                invoice: Some(invoice_str),
                amount: Some(total_amount),
                max_parts: Some(2),
                ..Default::default()
            },
        )?;
        ensure!(sent == payment_hash);

        let shard1_amount = self.until("Node 1 commits partial MPP shard 1 on ch1", |s| {
            let indexed = s
                .runtime
                .store(1)?
                .get_payment_hold_tlcs(payment_hash)
                .len()
                == 1;
            let tlc_amount = s.runtime.channel(1, &ch1).and_then(|st| {
                if st.tlc_state.waiting_ack {
                    return None;
                }
                st.tlc_state
                    .received_tlcs
                    .tlcs
                    .iter()
                    .find(|t| t.payment_hash == payment_hash)
                    .map(|t| t.amount)
            });
            Ok(indexed.then_some(tlc_amount).flatten())
        })?;
        ensure!(
            shard1_amount > 0 && shard1_amount < total_amount,
            "expected partial shard on ch1, got {shard1_amount} vs total {total_amount}"
        );
        ensure!(
            self.runtime.store(1)?.get_invoice_status(&payment_hash)
                == Some(CkbInvoiceStatus::Open),
            "invoice must remain Open while only partial shard 1 is committed"
        );

        // Force-close ch1 while only the partial shard has arrived.
        let commitment = self.confirm_force_close(ch1, 0, 1)?;
        self.until("Node 1 ch1 enters WAITING_ONCHAIN_SETTLEMENT", |s| {
            Ok(s.runtime
                .channel(1, &ch1)
                .is_some_and(|st| st.is_closed() && st.is_waiting_onchain_settlement())
                .then_some(()))
        })?;

        // Restart Node 1 so SettleHoldTlcSet re-evaluates the hold set with `self.tlcs.is_empty()`
        // and the partial shard residing on force-closed ch1.
        let crash1 = Fault::Crash(1).inject(&mut self.runtime)?;
        for _ in 0..5 {
            self.step()?;
        }
        crash1.heal(&mut self.runtime);
        self.until("Node 1 restarts after ch1 force-close", |s| {
            Ok(s.runtime.node_available(1).then_some(()))
        })?;
        self.trigger_channel_maintenance([1])?;
        for _ in 0..30 {
            self.step()?;
        }

        let status = self
            .runtime
            .store(1)?
            .get_invoice_status(&payment_hash)
            .context("missing amountless MPP invoice status")?;
        ensure!(
            status == CkbInvoiceStatus::Open,
            "BUG REPRODUCED: amountless manual MPP invoice transitioned from Open to {status:?} with only partial shard ({shard1_amount} < {total_amount}) on force-closed channel {ch1}!"
        );

        let mut early_settle = self.runtime.request(1, |reply| {
            FiberActorCommand::SettleInvoice(payment_hash, preimage, reply)
        })?;
        let early_res = self.until("Node 1 replies to premature SettleInvoice", |_| {
            receive(&mut early_settle)
        })?;
        ensure!(
            early_res.is_err(),
            "BUG REPRODUCED: SettleInvoice succeeded on partial on-chain amountless MPP set!"
        );
        ensure!(
            self.runtime.store(1)?.get_preimage(&payment_hash).is_none(),
            "preimage must not be persisted after premature SettleInvoice rejection"
        );

        // Now heal ch2 so the remaining shard arrives, completes the MPP total, transitions
        // the invoice to Received, and settles cleanly both off-chain (ch2) and on-chain (ch1).
        bh_ch2.heal(&mut self.runtime);
        let _ = Fault::Disconnect(0, 1).inject(&mut self.runtime)?;
        self.until(
            "Node 1 receives remaining shard on ch2 and marks invoice Received",
            |s| {
                let received = s.runtime.store(1)?.get_invoice_status(&payment_hash)
                    == Some(CkbInvoiceStatus::Received);
                let ch2_has_shard = s.runtime.channel(1, &ch2).is_some_and(|st| {
                    !st.tlc_state.waiting_ack
                        && st
                            .tlc_state
                            .received_tlcs
                            .tlcs
                            .iter()
                            .any(|t| t.payment_hash == payment_hash)
                });
                Ok((received && ch2_has_shard).then_some(()))
            },
        )?;

        let mut settle_reply = self.runtime.request(1, |reply| {
            FiberActorCommand::SettleInvoice(payment_hash, preimage, reply)
        })?;
        self.until("Node 1 settles complete amountless MPP invoice", |_| {
            receive(&mut settle_reply)?
                .transpose()
                .map_err(|e| anyhow::anyhow!("settle complete amountless MPP invoice: {e:?}"))
        })?;

        self.advance_clock_by(MILLI_SECONDS_PER_EPOCH * 2);
        let _spend = self.finish_onchain_close([0, 1], ch1, commitment)?;
        self.until(
            "amountless MPP invoice reaches Paid and payer payment succeeds",
            |s| {
                if s.runtime.elapsed().as_millis().is_multiple_of(50) {
                    s.scan_onchain([0, 1])?;
                }
                let paid = s.runtime.store(1)?.get_invoice_status(&payment_hash)
                    == Some(CkbInvoiceStatus::Paid);
                let payer_ok =
                    s.runtime.payment_status(0, payment_hash) == Some(PaymentStatus::Success);
                Ok((paid && payer_ok).then_some(()))
            },
        )?;

        crate::oracle::ConsistencyOracle::audit(
            &self.runtime,
            &[(
                crate::oracle::Endpoint::Public(0),
                crate::oracle::Endpoint::Public(1),
                payment_hash,
            )],
            &[(
                crate::oracle::Endpoint::Public(0),
                crate::oracle::Endpoint::Public(1),
                ch1,
            )],
        )?;
        self.runtime.note(format_args!(
            "amountless_mpp_partial_onchain passed shard1={shard1_amount} total={total_amount}"
        ));
        Ok(())
    }

    /// Watchtower reorg resubmission regression (`onchain-watchtower-reorg-resweep`):
    /// Open a channel with a held TLC, force-close, reveal the preimage so the watchtower
    /// broadcasts and confirms its settlement tx on chain, then reorg the chain to evict
    /// the watchtower's settlement tx(s) back out of the canonical chain while keeping the
    /// commitment tx confirmed. Verify the watchtower re-detects the unspent commitment cell
    /// and re-broadcasts + confirms settlement on the new canonical fork with zero stranded funds.
    pub(super) fn onchain_watchtower_reorg_resweep(&mut self) -> Result<()> {
        self.watchtower_reorg_resweep(false)
    }

    pub(super) fn onchain_watchtower_reorg_restart(&mut self) -> Result<()> {
        self.watchtower_reorg_resweep(true)
    }

    fn watchtower_reorg_resweep(&mut self, restart_tower: bool) -> Result<()> {
        use ckb_types::core::tx_pool::TxStatus;

        self.start_watchtowers([0, 1])?;
        let preimage = Hash256::from([0xC2; 32]);
        let [payer, payee] = [0usize, 1usize];
        let wallet_capacity = |node: usize, driver: &Driver| {
            driver
                .runtime
                .chain
                .watchtower_wallet_capacity(fnn::fiber::Privkey::from([(node + 1) as u8; 32]))
        };
        let channel = self.open_channel()?;
        let initial = [payer, payee].map(|node| wallet_capacity(node, self));
        let [from, to] = [payer, payee].map(|node| {
            self.runtime
                .channel(node, &channel)
                .context("missing channel state")
        });
        let from = from?;
        let to = to?;
        let funding = from
            .get_funding_transaction_outpoint()
            .context("funding output")?;
        let amount = (1_000 * 100_000_000).min(from.get_local_balance());
        ensure!(amount > 0, "no available balance for reorg resweep probe");
        let expected = [
            from.get_local_balance() + u128::from(from.local_reserved_ckb_amount) - amount,
            to.get_local_balance() + u128::from(to.local_reserved_ckb_amount) + amount,
        ];

        let payment: Hash256 = HashAlgorithm::CkbHash.hash(preimage).into();
        let payee_key = fnn::fiber::Privkey::from([(payee + 1) as u8; 32]);
        let invoice = InvoiceBuilder::new(Currency::Fibd)
            .amount(Some(amount))
            .payment_hash(payment)
            .payee_pub_key(self.runtime.peers[payee].into())
            .expiry_time(Duration::from_secs(30 * 24 * 3600))
            .build_with_sign(|message| {
                secp256k1::SECP256K1.sign_ecdsa_recoverable(message, &payee_key.0)
            })?;
        let invoice_string = invoice.to_string();
        let mut reply = self.runtime.request(payee, |reply| {
            FiberActorCommand::AddInvoice(invoice, None, reply)
        })?;
        self.until("reorg resweep hold invoice recorded", |_| {
            receive(&mut reply)?.transpose().map_err(Into::into)
        })?;
        let reply = self.runtime.request(payer, |reply| {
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
        ensure!(
            self.reply("submit reorg resweep payment", reply)?
                .payment_hash
                == payment
        );

        let tlc_id = self.until("both nodes committed held payment for reorg resweep", |s| {
            let received = s.runtime.nodes.borrow()[payee]
                .node
                .as_ref()
                .and_then(|node| node.store.get_invoice_status(&payment))
                == Some(CkbInvoiceStatus::Received);
            let [f, t] = [payer, payee].map(|node| s.runtime.channel(node, &channel));
            let Some((f, t)) = f.zip(t) else {
                return Ok(None);
            };
            if !received || f.tlc_state.waiting_ack || t.tlc_state.waiting_ack {
                return Ok(None);
            }
            let found = t
                .tlc_state
                .all_tlcs()
                .find(|tlc| tlc.payment_hash == payment)
                .map(|tlc| tlc.tlc_id);
            Ok(found)
        })?;

        let commitment = self.confirm_force_close(channel, payer, payee)?;
        ensure!(self.runtime.chain.confirmed_spend(&funding) == Some(commitment));

        // Reveal preimage on payee and advance past commitment delay so watchtower broadcasts
        // and confirms its settlement transaction on the initial canonical fork.
        self.reveal_preimage(payee, payment, preimage)?;
        self.advance_clock_by(10_000);

        let first_spend = self.until(
            "watchtower confirms initial settlement tx before reorg",
            |s| {
                if s.runtime.elapsed().as_millis().is_multiple_of(25) {
                    s.watchtower_check(payee)?;
                }
                Ok(s.runtime.chain.commitment_spend(commitment))
            },
        )?;
        let first_block = match self.runtime.chain.tx_status(first_spend) {
            Some(TxStatus::Committed(block_num, ..)) => block_num,
            other => anyhow::bail!(
                "expected initial watchtower settlement {first_spend} to be Committed, got {other:?}"
            ),
        };

        let recovery_tower = if restart_tower {
            let recovery_tower = self.tower(payee)?.clone();
            let store = recovery_tower
                .store
                .borrow()
                .clone()
                .context("missing external watchtower store")?;
            ensure!(
                self.runtime
                    .chain
                    .watchtower_matches_commitment(&store, &channel, commitment),
                "external watchtower lost the commitment snapshot before restart"
            );
            drop(store);
            self.tower(payer)?.enabled.send_replace(false);
            self.runtime.crash_watchtower(payee);
            self.until("both watchtowers stopped before settlement reorg", |s| {
                Ok(s.tower(payer)?.actor.borrow().is_none().then_some(()))
            })?;
            Some(recovery_tower)
        } else {
            None
        };

        // Reorg ALL confirmed settlement transactions descending from `commitment` (in reverse
        // chain order) so the commitment cell becomes unspent again while `commitment` itself
        // remains confirmed on chain.
        let mut settlement_chain = Vec::new();
        let mut cursor = first_spend;
        loop {
            settlement_chain.push(cursor);
            let next_spend = self
                .runtime
                .chain
                .confirmed_spend(&ckb_types::packed::OutPoint::new(cursor.into(), 0));
            match next_spend {
                Some(next) if next != cursor => cursor = next,
                _ => break,
            }
        }
        for tx_hash in settlement_chain.iter().rev() {
            let reorged = self.runtime.chain.reorg_committed_tx(*tx_hash);
            ensure!(
                reorged,
                "expected simulated chain to reorg watchtower settlement tx {tx_hash}"
            );
        }

        ensure!(
            matches!(
                self.runtime.chain.tx_status(commitment),
                Some(TxStatus::Committed(..))
            ),
            "commitment tx {commitment} must remain confirmed across settlement reorg"
        );
        ensure!(
            self.runtime.chain.commitment_spend(commitment).is_none()
                && !self.runtime.chain.commitment_settled(commitment),
            "commitment cell must be live/unspent immediately after settlement reorg"
        );
        self.runtime.note(format_args!(
            "reorged watchtower settlement chain={settlement_chain:?} (first_block={first_block}); commitment={commitment} remains confirmed"
        ));

        // Advance the chain clock past `WATCHTOWER_HOLD_MS` (30 min, well before the 24h HTLC
        // expiry) so the watchtower's single genesis fee cell leaves its mempool-hold window and
        // the new canonical fork is at a strictly higher block number, then let the watchtowers
        // re-detect the unspent commitment cell and re-sweep cleanly.
        self.advance_clock_by(31 * 60 * 1000);

        if let Some(tower) = recovery_tower {
            let timeout = ChainFault::Timeout(Duration::from_millis(15));
            self.coverage.arm("watchtower:resweep_rpc_timeout");
            let first_hit = self.runtime.tower_hits[payee].len();
            tower
                .access
                .set_for(ChainEndpoint::Watchtower, "send_transaction", timeout);
            self.runtime.restart_watchtower(payee);
            self.until("external watchtower restarted after the reorg", |_| {
                Ok(tower.actor.borrow().is_some().then_some(()))
            })?;
            let store = tower
                .store
                .borrow()
                .clone()
                .context("missing restarted watchtower store")?;
            ensure!(
                self.runtime
                    .chain
                    .watchtower_matches_commitment(&store, &channel, commitment),
                "restarted watchtower did not load the commitment snapshot"
            );
            self.watchtower_check(payee)?;
            self.until("first post-reorg sweep submission timed out", |s| {
                ensure!(
                    s.runtime.chain.commitment_spend(commitment).is_none(),
                    "sweep committed while the single active watchtower's RPC was timing out"
                );
                Ok(s.runtime.tower_hits[payee][first_hit..]
                    .iter()
                    .any(|hit| hit.request == "send_transaction" && hit.fault == timeout)
                    .then_some(()))
            })?;
            self.coverage
                .record_fired("watchtower:resweep_rpc_timeout", 1);
            tower.access.set(ChainFault::Healthy);
            self.watchtower_check(payee)?;
            self.until("restarted watchtower re-sweeps after RPC recovery", |s| {
                Ok(s.runtime.chain.commitment_spend(commitment))
            })?;
            self.tower(payer)?.enabled.send_replace(true);
        }
        let reswept_spend = self.finish_onchain_close([payer, payee], channel, commitment)?;
        let reswept_block = match self.runtime.chain.tx_status(reswept_spend) {
            Some(TxStatus::Committed(block_num, ..)) => block_num,
            other => anyhow::bail!(
                "expected reswept watchtower settlement {reswept_spend} to be Committed, got {other:?}"
            ),
        };
        ensure!(
            reswept_spend != first_spend || reswept_block > first_block,
            "watchtower settlement was not re-confirmed on a new canonical block: first=({first_spend}@{first_block}) reswept=({reswept_spend}@{reswept_block})"
        );
        ensure!(
            self.runtime.chain.commitment_settled(commitment),
            "commitment {commitment} is not fully settled after reorg resweep"
        );

        self.until(
            "Fiber reconciles on-chain payment after reorg resweep",
            |s| {
                if s.runtime.elapsed().as_millis().is_multiple_of(50) {
                    s.scan_onchain([payer, payee])?;
                }
                let settled = s.runtime.payment_status(payer, payment)
                    == Some(PaymentStatus::Success)
                    && s.runtime.nodes.borrow()[payee]
                        .node
                        .as_ref()
                        .and_then(|node| node.store.get_invoice_status(&payment))
                        == Some(CkbInvoiceStatus::Paid);
                Ok(settled.then_some(()))
            },
        )?;
        let receipt = self.runtime.nodes.borrow()[payee]
            .node
            .as_ref()
            .context("payee offline")?
            .store
            .get_onchain_tlc_settlement(&NodeId::local(), &channel, tlc_id, &payment)
            .context("missing on-chain TLC settlement receipt after reorg resweep")?;
        ensure!(
            receipt.preimage == Some(preimage),
            "reorg resweep recorded wrong preimage: expected {preimage}, got {:?}",
            receipt.preimage
        );

        let payout =
            [payer, payee].map(|node| wallet_capacity(node, self).checked_sub(initial[node]));
        let [Some(payer_payout), Some(payee_payout)] = payout else {
            anyhow::bail!("reorg resweep did not credit both wallets: {payout:?}");
        };
        for (actual, exp) in [payer_payout, payee_payout].into_iter().zip(expected) {
            ensure!(
                actual <= exp && exp - actual < 100_000_000,
                "unexpected on-chain payout {actual} for expected {exp} after reorg resweep"
            );
        }

        if restart_tower {
            let mut spent_inputs = std::collections::BTreeSet::new();
            let settlements = self.runtime.chain.commitment_settlements(commitment);
            ensure!(
                settlements.contains(&reswept_spend),
                "missing canonical re-sweep"
            );
            for tx_hash in settlements {
                let tx = self
                    .runtime
                    .chain
                    .confirmed_transaction(tx_hash)
                    .context("missing canonical settlement transaction")?;
                for input in tx.input_pts_iter() {
                    ensure!(
                        spent_inputs.insert(input.clone()),
                        "canonical settlements reused {input}"
                    );
                    ensure!(
                        self.runtime.chain.confirmed_spend(&input) == Some(tx_hash),
                        "canonical spend of {input} disagrees with settlement {tx_hash}"
                    );
                }
            }
            crate::oracle::WatchtowerWatchSetOracle::audit(&self.runtime)?;
        }

        self.coverage.hit("onchain_watchtower_reorg_reswept");
        self.runtime.note(format_args!(
            "onchain_watchtower_reorg_resweep passed: commitment={commitment} first={first_spend}@{first_block} reswept={reswept_spend}@{reswept_block} payouts=[{payer_payout}, {payee_payout}]"
        ));
        Ok(())
    }

    /// On-chain timeout-vs-preimage race regression (`onchain-timeout-preimage-race`):
    /// Open a channel, commit a held TLC with known preimage, have the adversarial payer
    /// force-close while the TLC is live and close to expiry while the payee reveals the
    /// preimage to its watchtower. Verify the payee's watchtower wins the race by claiming
    /// the TLC via preimage on-chain BEFORE the timeout branch can reclaim it, reaching
    /// `Paid` with zero fund loss.
    pub(super) fn onchain_timeout_preimage_race(&mut self) -> Result<()> {
        self.start_watchtowers([0, 1])?;
        let preimage = Hash256::from([0xD3; 32]);
        let [payer, payee] = [0usize, 1usize];
        let wallet_capacity = |node: usize, driver: &Driver| {
            driver
                .runtime
                .chain
                .watchtower_wallet_capacity(fnn::fiber::Privkey::from([(node + 1) as u8; 32]))
        };
        let channel = self.open_channel()?;
        let initial = [payer, payee].map(|node| wallet_capacity(node, self));
        let [from, to] = [payer, payee].map(|node| {
            self.runtime
                .channel(node, &channel)
                .context("missing channel state")
        });
        let from = from?;
        let to = to?;
        let funding = from
            .get_funding_transaction_outpoint()
            .context("funding output")?;
        let amount = (1_000 * 100_000_000).min(from.get_local_balance());
        ensure!(amount > 0, "no available balance for timeout-preimage race");
        let expected = [
            from.get_local_balance() + u128::from(from.local_reserved_ckb_amount) - amount,
            to.get_local_balance() + u128::from(to.local_reserved_ckb_amount) + amount,
        ];

        let payment: Hash256 = HashAlgorithm::CkbHash.hash(preimage).into();
        let payee_key = fnn::fiber::Privkey::from([(payee + 1) as u8; 32]);
        let invoice = InvoiceBuilder::new(Currency::Fibd)
            .amount(Some(amount))
            .payment_hash(payment)
            .payee_pub_key(self.runtime.peers[payee].into())
            .expiry_time(Duration::from_secs(30 * 24 * 3600))
            .build_with_sign(|message| {
                secp256k1::SECP256K1.sign_ecdsa_recoverable(message, &payee_key.0)
            })?;
        let invoice_string = invoice.to_string();
        let mut reply = self.runtime.request(payee, |reply| {
            FiberActorCommand::AddInvoice(invoice, None, reply)
        })?;
        self.until("timeout-preimage race hold invoice recorded", |_| {
            receive(&mut reply)?.transpose().map_err(Into::into)
        })?;
        let reply = self.runtime.request(payer, |reply| {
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
        ensure!(
            self.reply("submit timeout-preimage race payment", reply)?
                .payment_hash
                == payment
        );

        let (tlc_id, tlc_expiry) = self.until("both nodes committed held TLC for race", |s| {
            let received = s.runtime.nodes.borrow()[payee]
                .node
                .as_ref()
                .and_then(|node| node.store.get_invoice_status(&payment))
                == Some(CkbInvoiceStatus::Received);
            let [f, t] = [payer, payee].map(|node| s.runtime.channel(node, &channel));
            let Some((f, t)) = f.zip(t) else {
                return Ok(None);
            };
            if !received || f.tlc_state.waiting_ack || t.tlc_state.waiting_ack {
                return Ok(None);
            }
            let found = t
                .tlc_state
                .all_tlcs()
                .find(|tlc| tlc.payment_hash == payment)
                .map(|tlc| (tlc.tlc_id, tlc.expiry));
            Ok(found)
        })?;

        // Adversarial payer force-closes while the TLC is live.
        let commitment = self.confirm_force_close(channel, payer, payee)?;
        ensure!(self.runtime.chain.confirmed_spend(&funding) == Some(commitment));

        // Pause payee's watchtower while revealing the preimage before hold_expire_at so the
        // actual on-chain watchtower race happens right near `tlc_expiry - 5s`.
        self.tower(payee)?.enabled.send_replace(false);
        self.reveal_preimage(payee, payment, preimage)?;

        // Advance virtual clock close to TLC expiry (5 seconds remaining) so the timeout branch
        // is imminent while the TLC is still claimable via preimage.
        let race_target = tlc_expiry.saturating_sub(5_000);
        let now = self.clock_ms();
        if race_target > now {
            self.advance_clock_by(race_target - now);
        }
        ensure!(
            self.clock_ms() < tlc_expiry,
            "virtual clock must remain strictly before tlc_expiry={tlc_expiry} at race start"
        );

        // Adversarial payer triggers its watchtower while payee's watchtower resumes with the
        // revealed preimage; payee's watchtower must win the race via preimage claim before timeout.
        self.tower(payee)?.enabled.send_replace(true);
        self.until("timeout-preimage race payee watchtower restarted", |s| {
            Ok(s.tower(payee)?.actor.borrow().is_some().then_some(()))
        })?;
        self.watchtower_check(payer)?;
        self.scan_onchain([payer, payee])?;

        let spend = self.finish_onchain_close([payer, payee], channel, commitment)?;
        ensure!(
            self.runtime.chain.commitment_settled(commitment),
            "commitment {commitment} not settled in timeout-vs-preimage race"
        );
        self.until(
            "payee wins timeout-vs-preimage race and reconciles Paid",
            |s| {
                if s.runtime.elapsed().as_millis().is_multiple_of(50) {
                    s.scan_onchain([payer, payee])?;
                }
                let paid = s.runtime.nodes.borrow()[payee]
                    .node
                    .as_ref()
                    .and_then(|node| node.store.get_invoice_status(&payment))
                    == Some(CkbInvoiceStatus::Paid);
                let payer_ok =
                    s.runtime.payment_status(payer, payment) == Some(PaymentStatus::Success);
                Ok((paid && payer_ok).then_some(()))
            },
        )?;

        let receipt = self.runtime.nodes.borrow()[payee]
            .node
            .as_ref()
            .context("payee offline")?
            .store
            .get_onchain_tlc_settlement(&NodeId::local(), &channel, tlc_id, &payment)
            .context("missing payee on-chain TLC settlement receipt in race")?;
        ensure!(
            receipt.preimage == Some(preimage),
            "timeout branch unexpectedly beat preimage claim: expected Some({preimage}), got {:?}",
            receipt.preimage
        );

        let payout =
            [payer, payee].map(|node| wallet_capacity(node, self).checked_sub(initial[node]));
        let [Some(payer_payout), Some(payee_payout)] = payout else {
            anyhow::bail!("timeout-preimage race did not credit both wallets: {payout:?}");
        };
        for (actual, exp) in [payer_payout, payee_payout].into_iter().zip(expected) {
            ensure!(
                actual <= exp && exp - actual < 100_000_000,
                "unexpected on-chain payout {actual} for expected {exp} in timeout-preimage race"
            );
        }

        self.coverage.hit("onchain_timeout_preimage_race_won");
        self.runtime.note(format_args!(
            "onchain_timeout_preimage_race passed: commitment={commitment} spend={spend} tlc_expiry={tlc_expiry} payouts=[{payer_payout}, {payee_payout}]"
        ));
        Ok(())
    }

    /// Seeded active-TLC force-close + 1-block shallow reorg probe for `random --chaos`:
    /// commits a live hold TLC on an existing online channel, force-closes and confirms
    /// watchtower settlement, triggers a 1-block shallow reorg evicting the settlement tx(s)
    /// while keeping the commitment confirmed (optionally restarting the external watchtower),
    /// and verifies autonomous re-sweep, exact canonical spend uniqueness, watch-set integrity,
    /// and payout consistency.
    pub(super) fn active_tlc_force_close_reorg_probe(
        &mut self,
        channel: Hash256,
        endpoints: [usize; 2],
        preimage: Hash256,
        restart_external_tower: bool,
    ) -> Result<()> {
        use ckb_types::core::tx_pool::TxStatus;
        use rand::Rng;

        let [payer, payee] = endpoints;
        let probe_seed = u64::from_le_bytes(preimage.as_ref()[..8].try_into().expect("8 bytes"));
        let mut conflict_rng = domain_rng(probe_seed, b"confrg01");
        let conflicting_reorg = conflict_rng.random_bool(0.5);
        self.start_watchtowers(endpoints)?;
        self.drain_external_watchtowers()?;
        let wallet_capacity = |node: usize, driver: &Driver| {
            driver
                .runtime
                .chain
                .watchtower_wallet_capacity(fnn::fiber::Privkey::from([(node + 1) as u8; 32]))
        };
        let shared_wallet_capacity = |driver: &Driver| {
            driver
                .runtime
                .chain
                .watchtower_wallet_capacity(fnn::fiber::Privkey::from([0x57; 32]))
        };
        let initial = [payer, payee].map(|node| wallet_capacity(node, self));
        let initial_shared = shared_wallet_capacity(self);

        let [from, to] = endpoints.map(|node| {
            self.runtime
                .channel(node, &channel)
                .context("active-tlc reorg missing channel state")
        });
        let from = from?;
        let to = to?;
        let funding = from
            .get_funding_transaction_outpoint()
            .context("active-tlc reorg funding output")?;
        let amount = (1_000 * 100_000_000).min(from.get_local_balance());
        ensure!(
            amount > 0,
            "no available balance for active-tlc reorg probe"
        );
        let expected = [
            from.get_local_balance() + u128::from(from.local_reserved_ckb_amount) - amount,
            to.get_local_balance() + u128::from(to.local_reserved_ckb_amount) + amount,
        ];

        let payment: Hash256 = HashAlgorithm::CkbHash.hash(preimage).into();
        let payee_key = fnn::fiber::Privkey::from([(payee + 1) as u8; 32]);
        let invoice = InvoiceBuilder::new(Currency::Fibd)
            .amount(Some(amount))
            .payment_hash(payment)
            .payee_pub_key(self.runtime.peers[payee].into())
            .expiry_time(Duration::from_secs(30 * 24 * 3600))
            .build_with_sign(|message| {
                secp256k1::SECP256K1.sign_ecdsa_recoverable(message, &payee_key.0)
            })?;
        let invoice_string = invoice.to_string();
        let mut reply = self.runtime.request(payee, |reply| {
            FiberActorCommand::AddInvoice(invoice, None, reply)
        })?;
        self.until("active-tlc reorg hold invoice recorded", |_| {
            receive(&mut reply)?.transpose().map_err(Into::into)
        })?;
        let reply = self.runtime.request(payer, |reply| {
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
        ensure!(
            self.reply("submit active-tlc reorg payment", reply)?
                .payment_hash
                == payment
        );

        let tlc_id = self.until("both nodes committed held TLC for active-tlc reorg", |s| {
            let received = s.runtime.nodes.borrow()[payee]
                .node
                .as_ref()
                .and_then(|node| node.store.get_invoice_status(&payment))
                == Some(CkbInvoiceStatus::Received);
            let [f, t] = [payer, payee].map(|node| s.runtime.channel(node, &channel));
            let Some((f, t)) = f.zip(t) else {
                return Ok(None);
            };
            if !received || f.tlc_state.waiting_ack || t.tlc_state.waiting_ack {
                return Ok(None);
            }
            let found = t
                .tlc_state
                .all_tlcs()
                .find(|tlc| tlc.payment_hash == payment)
                .map(|tlc| tlc.tlc_id);
            Ok(found)
        })?;
        self.drain_external_watchtowers()?;

        if conflicting_reorg {
            let peer_commitment_tx = self.runtime.snapshot_commitment_tx(payee, &channel)?;
            let peer_commitment: Hash256 = peer_commitment_tx.hash().into();

            // 1. Node A (payer) force-closes and confirms its local commitment `tx_a`.
            let reply = self.runtime.request(payer, |reply| {
                FiberActorCommand::ControlFiberChannel(ChannelCommandWithId {
                    channel_id: channel,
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
            self.reply("broadcast conflicting-reorg initial force close", reply)?;
            let local_commitment_h256 = self.until(
                "conflicting-reorg initial force close confirmed on payer",
                |s| {
                    Ok(s.runtime.channel(payer, &channel).and_then(|state| {
                        if matches!(state.state, ChannelState::Closed(flags)
                            if flags.contains(CloseFlags::UNCOOPERATIVE_LOCAL))
                        {
                            state.shutdown_transaction_hash.clone()
                        } else {
                            None
                        }
                    }))
                },
            )?;
            let commitment_a = Hash256::from(local_commitment_h256);
            ensure!(self.runtime.chain.confirmed_spend(&funding) == Some(commitment_a));
            ensure!(
                peer_commitment != commitment_a,
                "peer competing commitment {peer_commitment} must differ from payer commitment {commitment_a}"
            );

            // 2. 1-block shallow reorg evicting `tx_a` from chain + mempool (un-consuming `funding`).
            ensure!(
                self.runtime.chain.reorg_and_evict_tx(commitment_a),
                "conflicting reorg failed to evict initial commitment {commitment_a}"
            );
            ensure!(
                self.runtime.chain.confirmed_spend(&funding).is_none()
                    && self.runtime.chain.live_cell(&funding).is_some(),
                "funding cell must be live again after evicting {commitment_a}"
            );

            // 3. Stage peer B's competing commitment `tx_b` in mempool (`Pending`), hold for a few
            //    deterministic ticks while exercising `scan_onchain`, then propose and confirm `tx_b`.
            let delay_steps = conflict_rng.random_range(2..=4usize);
            self.runtime.chain.set_mempool_delay_steps(delay_steps);
            self.runtime.chain.stage_pending_tx(peer_commitment_tx);
            let mut remaining = self.runtime.chain.mempool_delay_steps();
            while !self
                .runtime
                .chain
                .advance_mempool_step(peer_commitment, &mut remaining)
                .map_err(|err| {
                    anyhow::anyhow!("advance mempool step for {peer_commitment}: {err}")
                })?
            {
                self.scan_onchain([payer, payee])?;
                self.runtime.step()?;
                self.advance_clock_by(1_000);
            }
            self.runtime.chain.set_mempool_delay_steps(0);
            ensure!(
                self.runtime.chain.confirmed_spend(&funding) == Some(peer_commitment),
                "competing peer commitment {peer_commitment} must spend funding after reorg"
            );
            self.runtime.note(format_args!(
                "random conflicting-force-close-reorg evicted={commitment_a} winner={peer_commitment} delay_steps={delay_steps}"
            ));

            // 4. Reveal preimage at payee and drive watchtower + Fiber reconciliation on `[payer, payee]`.
            self.reveal_preimage(payee, payment, preimage)?;
            self.drain_external_watchtowers()?;
            self.advance_clock_by(10_000);

            let spend = self
                .finish_onchain_close([payer, payee], channel, peer_commitment)
                .with_context(|| {
                    let payer_st = self.runtime.channel(payer, &channel);
                    let payee_st = self.runtime.channel(payee, &channel);
                    format!(
                        "conflicting reorg finish_onchain_close failed: evicted={commitment_a} winner={peer_commitment} winner_spend={:?} winner_settled={} payer_state={:?} payer_shutdown_tx={:?} payee_state={:?} payee_shutdown_tx={:?}",
                        self.runtime.chain.commitment_spend(peer_commitment),
                        self.runtime.chain.commitment_settled(peer_commitment),
                        payer_st.as_ref().map(|s| s.state),
                        payer_st.as_ref().and_then(|s| s.shutdown_transaction_hash.clone()),
                        payee_st.as_ref().map(|s| s.state),
                        payee_st.as_ref().and_then(|s| s.shutdown_transaction_hash.clone()),
                    )
                })?;
            ensure!(
                self.runtime.chain.commitment_settled(peer_commitment),
                "winning commitment {peer_commitment} is not fully settled after conflicting reorg"
            );

            self.until(
                "Fiber reconciles active-tlc payment after conflicting commitment reorg",
                |s| {
                    if s.runtime.elapsed().as_millis().is_multiple_of(50) {
                        s.scan_onchain([payer, payee])?;
                    }
                    let settled = s.runtime.payment_status(payer, payment)
                        == Some(PaymentStatus::Success)
                        && s.runtime.nodes.borrow()[payee]
                            .node
                            .as_ref()
                            .and_then(|node| node.store.get_invoice_status(&payment))
                            == Some(CkbInvoiceStatus::Paid);
                    Ok(settled.then_some(()))
                },
            )?;
            let receipt = self.runtime.nodes.borrow()[payee]
                .node
                .as_ref()
                .context("payee offline")?
                .store
                .get_onchain_tlc_settlement(&NodeId::local(), &channel, tlc_id, &payment)
                .context("missing on-chain TLC settlement receipt after conflicting reorg")?;
            ensure!(
                receipt.preimage == Some(preimage),
                "conflicting reorg recorded wrong preimage: expected {preimage}, got {:?}",
                receipt.preimage
            );

            // Verify payout consistency.
            let (payer_payout, payee_payout) = if self.is_shared_external_watchtower() {
                let shared_payout = shared_wallet_capacity(self)
                    .checked_sub(initial_shared)
                    .context(
                        "conflicting reorg settlement did not credit shared watchtower wallet",
                    )?;
                let expected_total = expected[0] + expected[1];
                ensure!(
                    shared_payout <= expected_total && expected_total - shared_payout < 200_000_000,
                    "unexpected shared watchtower conflicting reorg payout {shared_payout} for expected {expected_total}"
                );
                (shared_payout, 0)
            } else {
                let payout = [0, 1]
                    .map(|side| wallet_capacity(endpoints[side], self).checked_sub(initial[side]));
                let [Some(payer_payout), Some(payee_payout)] = payout else {
                    anyhow::bail!(
                        "conflicting reorg settlement did not credit both wallets: {payout:?}"
                    );
                };
                for (actual, exp) in [payer_payout, payee_payout].into_iter().zip(expected) {
                    ensure!(
                        actual <= exp && exp - actual < 100_000_000,
                        "unexpected conflicting reorg payout {actual} for expected {exp}"
                    );
                }
                (payer_payout, payee_payout)
            };

            // Verify exact canonical spend uniqueness across all canonical settlements of `tx_b`.
            let mut spent_inputs = std::collections::BTreeSet::new();
            let settlements = self.runtime.chain.commitment_settlements(peer_commitment);
            ensure!(
                settlements.contains(&spend),
                "missing canonical conflicting-reorg settlement"
            );
            for tx_hash in settlements {
                let tx = self
                    .runtime
                    .chain
                    .confirmed_transaction(tx_hash)
                    .context("missing canonical conflicting-reorg settlement transaction")?;
                for input in tx.input_pts_iter() {
                    ensure!(
                        spent_inputs.insert(input.clone()),
                        "canonical conflicting-reorg settlements reused {input}"
                    );
                    ensure!(
                        self.runtime.chain.confirmed_spend(&input) == Some(tx_hash),
                        "canonical spend of {input} disagrees with settlement {tx_hash}"
                    );
                }
            }

            // Verify watch-set consistency.
            self.drain_external_watchtowers()?;
            crate::oracle::WatchtowerWatchSetOracle::audit(&self.runtime)?;

            self.coverage.hit("chaos_conflicting_force_close_reorg");
            self.runtime.note(format_args!(
                "random conflicting-force-close-reorg passed: {}->{} ch={channel} evicted={commitment_a} winner={peer_commitment} spend={spend} payouts=[{payer_payout}, {payee_payout}]",
                NAMES[payer], NAMES[payee]
            ));
            return Ok(());
        }

        let commitment = self.confirm_force_close(channel, payer, payee)?;
        ensure!(self.runtime.chain.confirmed_spend(&funding) == Some(commitment));

        self.reveal_preimage(payee, payment, preimage)?;
        self.drain_external_watchtowers()?;
        self.advance_clock_by(10_000);

        let first_spend = self.until(
            "watchtower confirms initial active-tlc settlement tx before reorg",
            |s| {
                if s.runtime.elapsed().as_millis().is_multiple_of(25) {
                    s.watchtower_check(payee)?;
                }
                Ok(s.runtime.chain.commitment_spend(commitment))
            },
        )?;
        let first_block = match self.runtime.chain.tx_status(first_spend) {
            Some(TxStatus::Committed(block_num, ..)) => block_num,
            other => anyhow::bail!(
                "expected initial active-tlc settlement {first_spend} to be Committed, got {other:?}"
            ),
        };

        let is_external = self.tower(payee)?.mode == TowerMode::External;
        let do_restart = restart_external_tower && is_external;
        let payee_server = self.tower_server_index(payee);
        let payer_server = self.tower_server_index(payer);
        if do_restart {
            let recovery_tower = self.tower(payee_server)?.clone();
            let store = recovery_tower
                .store
                .borrow()
                .clone()
                .context("missing external watchtower store before active-tlc reorg restart")?;
            ensure!(
                self.watchtower_matches_commitment_for_node(&store, payee, &channel, commitment),
                "external watchtower lost commitment snapshot before active-tlc reorg restart"
            );
            drop(store);
            if payer_server != payee_server {
                self.tower(payer_server)?.enabled.send_replace(false);
                self.until("payer external watchtower stopped before reorg", |s| {
                    Ok(s.tower(payer_server)?
                        .actor
                        .borrow()
                        .is_none()
                        .then_some(()))
                })?;
            }
            self.runtime.crash_watchtower(payee_server);
            self.until("payee external watchtower stopped before reorg", |s| {
                Ok(s.tower(payee_server)?
                    .actor
                    .borrow()
                    .is_none()
                    .then_some(()))
            })?;
        }

        // 1-block shallow reorg: evict all confirmed settlement txs descending from `commitment`
        // in reverse order while keeping `commitment` itself confirmed on chain.
        let mut settlement_chain = Vec::new();
        let mut cursor = first_spend;
        loop {
            settlement_chain.push(cursor);
            let next_spend = self
                .runtime
                .chain
                .confirmed_spend(&ckb_types::packed::OutPoint::new(cursor.into(), 0));
            match next_spend {
                Some(next) if next != cursor => cursor = next,
                _ => break,
            }
        }
        for tx_hash in settlement_chain.iter().rev() {
            let reorged = self.runtime.chain.reorg_committed_tx(*tx_hash);
            ensure!(
                reorged,
                "active-tlc reorg failed to evict settlement tx {tx_hash}"
            );
        }
        ensure!(
            matches!(
                self.runtime.chain.tx_status(commitment),
                Some(TxStatus::Committed(..))
            ),
            "commitment tx {commitment} must remain confirmed across active-tlc settlement reorg"
        );
        ensure!(
            self.runtime.chain.commitment_spend(commitment).is_none()
                && !self.runtime.chain.commitment_settled(commitment),
            "commitment cell must be live/unspent immediately after active-tlc settlement reorg"
        );
        self.runtime.note(format_args!(
            "random active-tlc-force-close-reorg evicted={settlement_chain:?} first_block={first_block} commitment={commitment} restart_tower={do_restart}"
        ));

        // Advance past WATCHTOWER_HOLD_MS (30 min, well before 24h HTLC expiry) so fee cells
        // leave mempool-hold and the new canonical fork is strictly higher.
        self.advance_clock_by(31 * 60 * 1000);

        if do_restart {
            self.runtime.restart_watchtower(payee_server);
            self.until(
                "external watchtower restarted after active-tlc reorg",
                |s| {
                    Ok(s.tower(payee_server)?
                        .actor
                        .borrow()
                        .is_some()
                        .then_some(()))
                },
            )?;
            if payer_server != payee_server {
                self.tower(payer_server)?.enabled.send_replace(true);
                self.until("payer external watchtower re-enabled after reorg", |s| {
                    Ok(s.tower(payer_server)?
                        .actor
                        .borrow()
                        .is_some()
                        .then_some(()))
                })?;
            }
            self.coverage
                .hit("chaos_active_tlc_reorg_watchtower_restart");
        }

        let reswept_spend = self.finish_onchain_close([payer, payee], channel, commitment)?;
        let reswept_block = match self.runtime.chain.tx_status(reswept_spend) {
            Some(TxStatus::Committed(block_num, ..)) => block_num,
            other => anyhow::bail!(
                "expected reswept active-tlc settlement {reswept_spend} to be Committed, got {other:?}"
            ),
        };
        ensure!(
            reswept_spend != first_spend || reswept_block > first_block,
            "active-tlc settlement was not re-confirmed on a new canonical block: first=({first_spend}@{first_block}) reswept=({reswept_spend}@{reswept_block})"
        );
        ensure!(
            self.runtime.chain.commitment_settled(commitment),
            "commitment {commitment} is not fully settled after active-tlc reorg resweep"
        );

        self.until(
            "Fiber reconciles active-tlc payment after reorg resweep",
            |s| {
                if s.runtime.elapsed().as_millis().is_multiple_of(50) {
                    s.scan_onchain([payer, payee])?;
                }
                let settled = s.runtime.payment_status(payer, payment)
                    == Some(PaymentStatus::Success)
                    && s.runtime.nodes.borrow()[payee]
                        .node
                        .as_ref()
                        .and_then(|node| node.store.get_invoice_status(&payment))
                        == Some(CkbInvoiceStatus::Paid);
                Ok(settled.then_some(()))
            },
        )?;
        let receipt = self.runtime.nodes.borrow()[payee]
            .node
            .as_ref()
            .context("payee offline")?
            .store
            .get_onchain_tlc_settlement(&NodeId::local(), &channel, tlc_id, &payment)
            .context("missing on-chain TLC settlement receipt after active-tlc reorg")?;
        ensure!(
            receipt.preimage == Some(preimage),
            "active-tlc reorg recorded wrong preimage: expected {preimage}, got {:?}",
            receipt.preimage
        );

        // Verify payout consistency.
        let (payer_payout, payee_payout) = if self.is_shared_external_watchtower() {
            let shared_payout = shared_wallet_capacity(self)
                .checked_sub(initial_shared)
                .context("active-tlc reorg resweep did not credit shared watchtower wallet")?;
            let expected_total = expected[0] + expected[1];
            ensure!(
                shared_payout <= expected_total && expected_total - shared_payout < 200_000_000,
                "unexpected shared watchtower active-tlc reorg payout {shared_payout} for expected {expected_total}"
            );
            (shared_payout, 0)
        } else {
            let payout = [0, 1]
                .map(|side| wallet_capacity(endpoints[side], self).checked_sub(initial[side]));
            let [Some(payer_payout), Some(payee_payout)] = payout else {
                anyhow::bail!("active-tlc reorg resweep did not credit both wallets: {payout:?}");
            };
            for (actual, exp) in [payer_payout, payee_payout].into_iter().zip(expected) {
                ensure!(
                    actual <= exp && exp - actual < 100_000_000,
                    "unexpected active-tlc reorg payout {actual} for expected {exp}"
                );
            }
            (payer_payout, payee_payout)
        };

        // Verify exact canonical spend uniqueness across all canonical settlements.
        let mut spent_inputs = std::collections::BTreeSet::new();
        let settlements = self.runtime.chain.commitment_settlements(commitment);
        ensure!(
            settlements.contains(&reswept_spend),
            "missing canonical active-tlc re-sweep"
        );
        for tx_hash in settlements {
            let tx = self
                .runtime
                .chain
                .confirmed_transaction(tx_hash)
                .context("missing canonical active-tlc settlement transaction")?;
            for input in tx.input_pts_iter() {
                ensure!(
                    spent_inputs.insert(input.clone()),
                    "canonical active-tlc settlements reused {input}"
                );
                ensure!(
                    self.runtime.chain.confirmed_spend(&input) == Some(tx_hash),
                    "canonical spend of {input} disagrees with settlement {tx_hash}"
                );
            }
        }

        // Verify watch-set consistency.
        self.drain_external_watchtowers()?;
        crate::oracle::WatchtowerWatchSetOracle::audit(&self.runtime)?;

        self.coverage.hit("chaos_active_tlc_force_close_reorg");
        self.runtime.note(format_args!(
            "random active-tlc-force-close-reorg passed: {}->{} ch={channel} commitment={commitment} first={first_spend}@{first_block} reswept={reswept_spend}@{reswept_block} payouts=[{payer_payout}, {payee_payout}]",
            NAMES[payer], NAMES[payee]
        ));
        Ok(())
    }

    /// Seeded 2-block deep reorg (two-stage force-close commitment + TLC settlement interlocked
    /// rollback) probe for `random --chaos`:
    /// opens a fresh channel with a live in-flight hold TLC (seeded between preimage-known claim
    /// and expiry timeout sweep), confirms the force-close commitment at height `H` and its
    /// 2nd-stage TLC settlement at height `H_settle > H`, then triggers a 2-block deep reorg back
    /// to `H-1` rolling back BOTH `H_settle` and `H`:
    /// - Variant A: rolls `commitment_a` back to mempool (`Pending`), mines empty fork blocks, and
    ///   re-confirms `commitment_a` + 2nd-stage settlement on the canonical fork.
    /// - Variant B: evicts `commitment_a` and confirms the counterparty's competing commitment
    ///   `commitment_b` on the canonical fork, forcing `ChannelActor` and `WatchtowerActor` to
    ///   re-derive and confirm a brand-new 2nd-stage settlement tx spending `commitment_b`.
    pub(super) fn run_seeded_deep_two_block_reorg_settlement_probe(
        &mut self,
        seed: u64,
    ) -> Result<()> {
        use ckb_types::core::tx_pool::TxStatus;
        use rand::seq::IndexedRandom;
        use rand::Rng;

        let mut rng = domain_rng(seed, b"deep2rg0");
        let trigger_prob = if super::faults::FaultProfile::from_seed(seed)
            == super::faults::FaultProfile::ChainReorgStress
        {
            0.9
        } else {
            0.5
        };
        if !rng.random_bool(trigger_prob) {
            return Ok(());
        }

        let n_peers = self.runtime.peers.len();
        let mut pairs = Vec::new();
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
        let Some(&(payer, payee)) = pairs.choose(&mut rng) else {
            return Ok(());
        };
        let endpoints = [payer, payee];
        let claim_via_preimage = rng.random_bool(0.5);
        let competing_commitment = rng.random_bool(0.5);
        let preimage = Hash256::from(rng.random::<[u8; 32]>());

        self.start_watchtowers(endpoints)?;
        self.drain_external_watchtowers()?;
        let edge = self.public_edge(payer, payee, super::FUNDING_AMOUNT, 0)?;
        let channel = edge.channel;

        let wallet_capacity = |node: usize, driver: &Driver| {
            driver
                .runtime
                .chain
                .watchtower_wallet_capacity(fnn::fiber::Privkey::from([(node + 1) as u8; 32]))
        };
        let shared_wallet_capacity = |driver: &Driver| {
            driver
                .runtime
                .chain
                .watchtower_wallet_capacity(fnn::fiber::Privkey::from([0x57; 32]))
        };
        let initial = [payer, payee].map(|node| wallet_capacity(node, self));
        let initial_shared = shared_wallet_capacity(self);

        let [from, to] = endpoints.map(|node| {
            self.runtime
                .channel(node, &channel)
                .context("deep-2blk-reorg missing channel state")
        });
        let from = from?;
        let to = to?;
        let funding = from
            .get_funding_transaction_outpoint()
            .context("deep-2blk-reorg funding output")?;
        let amount = (1_000 * 100_000_000).min(from.get_local_balance());
        ensure!(amount > 0, "no available balance for deep-2blk-reorg probe");
        let from_total = from.get_local_balance() + u128::from(from.local_reserved_ckb_amount);
        let to_total = to.get_local_balance() + u128::from(to.local_reserved_ckb_amount);
        let expected = if claim_via_preimage {
            [from_total - amount, to_total + amount]
        } else {
            [from_total, to_total]
        };

        let payment: Hash256 = HashAlgorithm::CkbHash.hash(preimage).into();
        let payee_key = fnn::fiber::Privkey::from([(payee + 1) as u8; 32]);
        let invoice = InvoiceBuilder::new(Currency::Fibd)
            .amount(Some(amount))
            .payment_hash(payment)
            .payee_pub_key(self.runtime.peers[payee].into())
            .expiry_time(Duration::from_secs(30 * 24 * 3600))
            .build_with_sign(|message| {
                secp256k1::SECP256K1.sign_ecdsa_recoverable(message, &payee_key.0)
            })?;
        let invoice_string = invoice.to_string();
        let mut reply = self.runtime.request(payee, |reply| {
            FiberActorCommand::AddInvoice(invoice, None, reply)
        })?;
        self.until("deep-2blk-reorg hold invoice recorded", |_| {
            receive(&mut reply)?.transpose().map_err(Into::into)
        })?;
        let reply = self.runtime.request(payer, |reply| {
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
        ensure!(
            self.reply("submit deep-2blk-reorg payment", reply)?
                .payment_hash
                == payment
        );

        let (tlc_id, tlc_expiry) =
            self.until("both nodes committed held TLC for deep-2blk-reorg", |s| {
                let received = s.runtime.nodes.borrow()[payee]
                    .node
                    .as_ref()
                    .and_then(|node| node.store.get_invoice_status(&payment))
                    == Some(CkbInvoiceStatus::Received);
                let [f, t] = [payer, payee].map(|node| s.runtime.channel(node, &channel));
                let Some((f, t)) = f.zip(t) else {
                    return Ok(None);
                };
                if !received || f.tlc_state.waiting_ack || t.tlc_state.waiting_ack {
                    return Ok(None);
                }
                let found = t
                    .tlc_state
                    .all_tlcs()
                    .find(|tlc| tlc.payment_hash == payment)
                    .map(|tlc| (tlc.tlc_id, tlc.expiry));
                Ok(found)
            })?;
        self.drain_external_watchtowers()?;

        // Snapshot counterparty's competing commitment tx before force-close for Variant B.
        let peer_commitment_tx = self.runtime.snapshot_commitment_tx(payee, &channel)?;
        let peer_commitment: Hash256 = peer_commitment_tx.hash().into();

        // Stage 1 (height H): payer force-closes and confirms its local commitment `commitment_a`.
        let commitment_a = self.confirm_force_close(channel, payer, payee)?;
        ensure!(
            self.runtime.chain.confirmed_spend(&funding) == Some(commitment_a),
            "deep-2blk-reorg: funding must be spent by commitment_a {commitment_a}"
        );
        ensure!(
            peer_commitment != commitment_a,
            "deep-2blk-reorg: competing commitment {peer_commitment} must differ from {commitment_a}"
        );
        let commit_block = match self.runtime.chain.tx_status(commitment_a) {
            Some(TxStatus::Committed(block_num, ..)) => block_num,
            other => anyhow::bail!(
                "deep-2blk-reorg: expected commitment_a {commitment_a} Committed, got {other:?}"
            ),
        };

        // Stage 2 (height H_settle > H): confirm 2nd-stage TLC settlement (preimage claim or timeout).
        if claim_via_preimage {
            self.reveal_preimage(payee, payment, preimage)?;
            self.drain_external_watchtowers()?;
            self.advance_clock_by(10_000);
        } else {
            self.advance_clock_past(tlc_expiry);
        }

        let first_spend = self.until(
            "deep-2blk-reorg: watchtower confirms full 2nd-stage TLC settlement lineage",
            |s| {
                if s.runtime.elapsed().as_millis().is_multiple_of(25) {
                    s.watchtower_check(payee)?;
                    s.watchtower_check(payer)?;
                }
                if !s.runtime.chain.commitment_settled(commitment_a) {
                    return Ok(None);
                }
                Ok(s.runtime.chain.commitment_spend(commitment_a))
            },
        )?;
        // Collect all confirmed settlement txs descending from `commitment_a` in
        // parent-before-child order so rollback evicts children before parents.
        let mut settlement_chain = Vec::new();
        let mut cursor = first_spend;
        loop {
            settlement_chain.push(cursor);
            let next_spend = self
                .runtime
                .chain
                .confirmed_spend(&ckb_types::packed::OutPoint::new(cursor.into(), 0));
            match next_spend {
                Some(next) if next != cursor => cursor = next,
                _ => break,
            }
        }
        let all_settlements = self.runtime.chain.commitment_settlements(commitment_a);
        ensure!(
            settlement_chain.len() == all_settlements.len()
                && settlement_chain.iter().all(|h| all_settlements.contains(h)),
            "deep-2blk-reorg: settlement lineage {settlement_chain:?} does not match full settlement set {all_settlements:?}"
        );
        let mut max_settle_block = 0u64;
        for &tx_hash in &settlement_chain {
            let block_num = match self.runtime.chain.tx_status(tx_hash) {
                Some(TxStatus::Committed(block_num, ..)) => block_num,
                other => anyhow::bail!(
                    "deep-2blk-reorg: expected initial settlement {tx_hash} Committed, got {other:?}"
                ),
            };
            ensure!(
                block_num > commit_block,
                "deep-2blk-reorg: 2nd-stage settlement block {block_num} must be strictly after commitment block {commit_block}"
            );
            max_settle_block = max_settle_block.max(block_num);
        }

        // Trigger 2-block deep reorg back to H-1: roll back ALL 2nd-stage settlement txs AND
        // the confirmed force-close commitment tx `commitment_a`.
        for tx_hash in settlement_chain.iter().rev() {
            ensure!(
                self.runtime.chain.reorg_and_evict_tx(*tx_hash),
                "deep-2blk-reorg: failed to evict 2nd-stage settlement tx {tx_hash}"
            );
        }

        let delay_steps = rng.random_range(2..=4usize);
        let winning_commitment = if competing_commitment {
            // Variant B: evict `commitment_a` and confirm counterparty's competing commitment on
            // the heavier canonical fork, forcing re-derivation of a brand-new 2nd-stage sweep.
            ensure!(
                self.runtime.chain.reorg_and_evict_tx(commitment_a),
                "deep-2blk-reorg Variant B: failed to evict commitment_a {commitment_a}"
            );
            ensure!(
                self.runtime.chain.confirmed_spend(&funding).is_none()
                    && self.runtime.chain.live_cell(&funding).is_some()
                    && self.runtime.chain.tx_status(commitment_a).is_none()
                    && self.runtime.chain.commitment_spend(commitment_a).is_none(),
                "deep-2blk-reorg Variant B: funding cell must be live and commitment_a evicted"
            );

            // Do NOT advance past WATCHTOWER_HOLD_MS (30 min): leave the evicted 2nd-stage
            // settlement's fee cells within the hold window so post-reorg resweep genuinely
            // exercises `reconcile_watchtower_held_cells` immediately on the new canonical fork.
            self.advance_clock_by(10_000);

            self.runtime.chain.set_mempool_delay_steps(delay_steps);
            self.runtime.chain.stage_pending_tx(peer_commitment_tx);
            let mut remaining = self.runtime.chain.mempool_delay_steps();
            while !self
                .runtime
                .chain
                .advance_mempool_step(peer_commitment, &mut remaining)
                .map_err(|err| {
                    anyhow::anyhow!(
                        "deep-2blk-reorg Variant B advance mempool for {peer_commitment}: {err}"
                    )
                })?
            {
                self.scan_onchain(endpoints)?;
                self.runtime.step()?;
                self.advance_clock_by(1_000);
            }
            self.runtime.chain.set_mempool_delay_steps(0);
            ensure!(
                self.runtime.chain.confirmed_spend(&funding) == Some(peer_commitment),
                "deep-2blk-reorg Variant B: competing commitment {peer_commitment} must spend funding"
            );
            peer_commitment
        } else {
            // Variant A: roll `commitment_a` back to mempool (`Pending`), mine 2+ empty fork blocks
            // from H-1 while scanning on-chain, then re-confirm `commitment_a` at a new height.
            ensure!(
                self.runtime.chain.reorg_committed_tx(commitment_a),
                "deep-2blk-reorg Variant A: failed to roll back commitment_a {commitment_a}"
            );
            ensure!(
                self.runtime.chain.confirmed_spend(&funding).is_none()
                    && self.runtime.chain.live_cell(&funding).is_some()
                    && self.runtime.chain.tx_status(commitment_a) == Some(TxStatus::Pending)
                    && self.runtime.chain.commitment_spend(commitment_a).is_none(),
                "deep-2blk-reorg Variant A: funding cell must be live and commitment_a Pending"
            );

            // Do NOT advance past WATCHTOWER_HOLD_MS (30 min): leave the evicted 2nd-stage
            // settlement's fee cells within the hold window so post-reorg resweep genuinely
            // exercises `reconcile_watchtower_held_cells` immediately on the new canonical fork.
            self.advance_clock_by(10_000);

            let mut remaining = delay_steps;
            while !self
                .runtime
                .chain
                .advance_mempool_step(commitment_a, &mut remaining)
                .map_err(|err| {
                    anyhow::anyhow!(
                        "deep-2blk-reorg Variant A advance mempool for {commitment_a}: {err}"
                    )
                })?
            {
                self.scan_onchain(endpoints)?;
                self.runtime.step()?;
                self.advance_clock_by(1_000);
            }
            ensure!(
                self.runtime.chain.confirmed_spend(&funding) == Some(commitment_a),
                "deep-2blk-reorg Variant A: re-mined commitment_a {commitment_a} must spend funding"
            );
            commitment_a
        };

        let new_commit_block = match self.runtime.chain.tx_status(winning_commitment) {
            Some(TxStatus::Committed(block_num, ..)) => block_num,
            other => anyhow::bail!(
                "deep-2blk-reorg: expected winning commitment {winning_commitment} Committed, got {other:?}"
            ),
        };
        ensure!(
            new_commit_block > max_settle_block,
            "deep-2blk-reorg: canonical commitment block {new_commit_block} must be strictly above orphaned settlement block {max_settle_block}"
        );
        self.runtime.note(format_args!(
            "deep-2blk-reorg: {}->{} ch={channel} path={} variant={} evicted_commit={commitment_a}@{commit_block} evicted_settle={settlement_chain:?}@{max_settle_block} winner={winning_commitment}@{new_commit_block}",
            NAMES[payer],
            NAMES[payee],
            if claim_via_preimage { "preimage" } else { "timeout" },
            if competing_commitment { "B-competing" } else { "A-remine" },
        ));

        self.advance_clock_by(10_000);

        // When external watchtower(s) are active on the preimage-claim path, inject a transient
        // Watchtower RPC fault (seeded between `DropRequest` and `AuthRejectionProbe`, `once: true`)
        // right before the post-reorg resweep window by re-announcing the preimage, then clear the
        // fault and re-deliver on `DropRequest` so the watchtower recovers and completes resweep cleanly.
        if claim_via_preimage
            && self
                .tower(payee)
                .is_ok_and(|tower| tower.mode == TowerMode::External && *tower.enabled.borrow())
        {
            let client_tower = self.tower(payee)?.clone();
            let is_drop = rng.random_bool(0.5);
            let (fault, fault_cov_key) = if is_drop {
                (
                    TowerRpcFault::DropRequest {
                        method: Some("create_preimage"),
                        once: true,
                    },
                    "chaos:tower-rpc-drop-request",
                )
            } else {
                (
                    TowerRpcFault::AuthRejectionProbe {
                        method: Some("create_preimage"),
                        once: true,
                    },
                    "chaos:tower-rpc-auth-rejection",
                )
            };
            let hits_before = client_tower.rpc.hits();
            let failures_before = client_tower.preimage_failures();
            struct TowerRpcFaultGuard(crate::tower::TowerRpcControl);
            impl Drop for TowerRpcFaultGuard {
                fn drop(&mut self) {
                    self.0.set_fault(None);
                }
            }
            self.coverage.arm("chaos:tower-rpc");
            self.runtime.note(format_args!(
                "deep-2blk-reorg arming transient external watchtower RPC fault on {}: {fault:?}",
                NAMES[payee]
            ));
            client_tower.rpc.set_fault(Some(fault));
            let _fault_guard = TowerRpcFaultGuard(client_tower.rpc.clone());
            self.reveal_preimage(payee, payment, preimage)?;
            self.until(
                "deep-2blk-reorg external watchtower RPC fault hits before resweep",
                |_| Ok((client_tower.rpc.hits() > hits_before).then_some(())),
            )?;
            drop(_fault_guard);
            if is_drop {
                // Re-deliver after the transient DropRequest clears so watchtower recovery is exercised.
                self.reveal_preimage(payee, payment, preimage)?;
            }
            self.drain_external_watchtowers()?;
            let failures_after = client_tower.preimage_failures();
            if is_drop {
                ensure!(
                    failures_after == failures_before + 1,
                    "deep-2blk-reorg expected exactly 1 preimage RPC failure under DropRequest and clean recovery on {}, before={failures_before} after={failures_after}",
                    NAMES[payee]
                );
            } else {
                ensure!(
                    failures_after == failures_before,
                    "deep-2blk-reorg AuthRejectionProbe reported an auth-bypass or unexpected preimage RPC failure on {}, before={failures_before} after={failures_after}",
                    NAMES[payee]
                );
            }
            self.coverage.record_fired("chaos:tower-rpc", 1);
            self.coverage.hit(fault_cov_key);
            self.runtime.note(format_args!(
                "deep-2blk-reorg cleared transient external watchtower RPC fault on {}: key={fault_cov_key} hit=true",
                NAMES[payee]
            ));
        }

        let reswept_spend = self
            .finish_onchain_close(endpoints, channel, winning_commitment)
            .with_context(|| {
                let payer_st = self.runtime.channel(payer, &channel);
                let payee_st = self.runtime.channel(payee, &channel);
                format!(
                    "deep-2blk-reorg finish_onchain_close failed: path={} variant={} winner={winning_commitment} winner_spend={:?} winner_settled={} payer_state={:?} payer_tx={:?} payee_state={:?} payee_tx={:?}",
                    if claim_via_preimage { "preimage" } else { "timeout" },
                    if competing_commitment { "B" } else { "A" },
                    self.runtime.chain.commitment_spend(winning_commitment),
                    self.runtime.chain.commitment_settled(winning_commitment),
                    payer_st.as_ref().map(|s| s.state),
                    payer_st.as_ref().and_then(|s| s.shutdown_transaction_hash.clone()),
                    payee_st.as_ref().map(|s| s.state),
                    payee_st.as_ref().and_then(|s| s.shutdown_transaction_hash.clone()),
                )
            })?;
        let reswept_block = match self.runtime.chain.tx_status(reswept_spend) {
            Some(TxStatus::Committed(block_num, ..)) => block_num,
            other => anyhow::bail!(
                "deep-2blk-reorg: expected reswept settlement {reswept_spend} Committed, got {other:?}"
            ),
        };
        ensure!(
            reswept_block >= new_commit_block && reswept_block > max_settle_block,
            "deep-2blk-reorg: reswept settlement block {reswept_block} must be on new canonical fork (new_commit={new_commit_block}, max_settle={max_settle_block})"
        );
        ensure!(
            self.runtime.chain.commitment_settled(winning_commitment),
            "deep-2blk-reorg: winning commitment {winning_commitment} is not fully settled"
        );
        for node in endpoints {
            let st = self
                .runtime
                .channel(node, &channel)
                .context("deep-2blk-reorg missing closed channel state")?;
            ensure!(
                matches!(st.state, ChannelState::Closed(_)) && !st.is_waiting_onchain_settlement(),
                "deep-2blk-reorg: node {} left channel {channel} in {:?} (dangling WaitingOnchainSettlement)",
                NAMES[node],
                st.state
            );
        }

        // Verify payment & invoice outcome consistency on both endpoints.
        if claim_via_preimage {
            self.until(
                "deep-2blk-reorg: Fiber reconciles preimage-claimed payment",
                |s| {
                    if s.runtime.elapsed().as_millis().is_multiple_of(50) {
                        s.scan_onchain(endpoints)?;
                    }
                    let settled = s.runtime.payment_status(payer, payment)
                        == Some(PaymentStatus::Success)
                        && s.runtime.nodes.borrow()[payee]
                            .node
                            .as_ref()
                            .and_then(|node| node.store.get_invoice_status(&payment))
                            == Some(CkbInvoiceStatus::Paid);
                    Ok(settled.then_some(()))
                },
            )?;
            let receipt = self.runtime.nodes.borrow()[payee]
                .node
                .as_ref()
                .context("deep-2blk-reorg payee offline")?
                .store
                .get_onchain_tlc_settlement(&NodeId::local(), &channel, tlc_id, &payment)
                .context("deep-2blk-reorg missing on-chain TLC settlement receipt")?;
            ensure!(
                receipt.preimage == Some(preimage),
                "deep-2blk-reorg recorded wrong preimage: expected {preimage}, got {:?}",
                receipt.preimage
            );
        } else {
            self.until(
                "deep-2blk-reorg: Fiber reconciles timed-out payment as Failed",
                |s| {
                    if s.runtime.elapsed().as_millis().is_multiple_of(50) {
                        s.scan_onchain(endpoints)?;
                    }
                    Ok(
                        (s.runtime.payment_status(payer, payment) == Some(PaymentStatus::Failed))
                            .then_some(()),
                    )
                },
            )?;
            ensure!(
                self.runtime.nodes.borrow()[payee]
                    .node
                    .as_ref()
                    .and_then(|node| node.store.get_invoice_status(&payment))
                    != Some(CkbInvoiceStatus::Paid),
                "deep-2blk-reorg: timed-out invoice was unexpectedly marked Paid"
            );
        }

        // Verify strict CKB payout conservation.
        let (payer_payout, payee_payout) = if self.is_shared_external_watchtower() {
            let shared_payout = shared_wallet_capacity(self)
                .checked_sub(initial_shared)
                .context("deep-2blk-reorg did not credit shared watchtower wallet")?;
            let expected_total = expected[0] + expected[1];
            ensure!(
                shared_payout <= expected_total && expected_total - shared_payout < 200_000_000,
                "deep-2blk-reorg unexpected shared watchtower payout {shared_payout} for expected {expected_total}"
            );
            (shared_payout, 0)
        } else {
            let payout = [0, 1]
                .map(|side| wallet_capacity(endpoints[side], self).checked_sub(initial[side]));
            let [Some(payer_payout), Some(payee_payout)] = payout else {
                anyhow::bail!("deep-2blk-reorg did not credit both wallets: {payout:?}");
            };
            for (actual, exp) in [payer_payout, payee_payout].into_iter().zip(expected) {
                ensure!(
                    actual <= exp && exp - actual < 100_000_000,
                    "deep-2blk-reorg unexpected payout {actual} for expected {exp}"
                );
            }
            (payer_payout, payee_payout)
        };

        // Verify exact canonical spend uniqueness across all canonical settlements.
        let mut spent_inputs = std::collections::BTreeSet::new();
        let settlements = self
            .runtime
            .chain
            .commitment_settlements(winning_commitment);
        ensure!(
            settlements.contains(&reswept_spend),
            "deep-2blk-reorg missing canonical reswept settlement"
        );
        for tx_hash in settlements {
            let tx = self
                .runtime
                .chain
                .confirmed_transaction(tx_hash)
                .context("deep-2blk-reorg missing canonical settlement transaction")?;
            for input in tx.input_pts_iter() {
                ensure!(
                    spent_inputs.insert(input.clone()),
                    "deep-2blk-reorg canonical settlements reused {input}"
                );
                ensure!(
                    self.runtime.chain.confirmed_spend(&input) == Some(tx_hash),
                    "deep-2blk-reorg canonical spend of {input} disagrees with settlement {tx_hash}"
                );
            }
        }

        // Verify watch-set, consistency oracle, and payment-hash index integrity.
        self.drain_external_watchtowers()?;
        crate::oracle::WatchtowerWatchSetOracle::audit(&self.runtime)?;
        crate::oracle::ConsistencyOracle::audit(
            &self.runtime,
            &[(
                crate::oracle::Endpoint::Public(payer),
                crate::oracle::Endpoint::Public(payee),
                payment,
            )],
            &[(
                crate::oracle::Endpoint::Public(payer),
                crate::oracle::Endpoint::Public(payee),
                channel,
            )],
        )?;
        for node in endpoints {
            let store = self.runtime.store(node)?;
            fnn::simulation::verify_payment_hash_index(&store)
                .map_err(|err| anyhow::anyhow!("{} payment-hash index: {err}", NAMES[node]))?;
        }

        self.coverage.hit("chaos_deep_two_block_reorg_settlement");
        self.coverage
            .hit("chaos_deep_reorg_immediate_held_cell_release");
        self.runtime.note(format_args!(
            "deep-2blk-reorg passed: {}->{} ch={channel} path={} variant={} winner={winning_commitment}@{new_commit_block} reswept={reswept_spend}@{reswept_block} payouts=[{payer_payout}, {payee_payout}]",
            NAMES[payer],
            NAMES[payee],
            if claim_via_preimage { "preimage" } else { "timeout" },
            if competing_commitment { "B-competing" } else { "A-remine" },
        ));
        Ok(())
    }

    /// Seeded random-swarm probe exercising public multi-hop Trampoline routing
    /// (`payer -> relay -> payee`) combined with on-chain force-close (either upstream
    /// `payer<->relay` or downstream `relay<->payee`), 1-block settlement reorg, and
    /// optional mid-flight `relay` crash/restart.
    pub(super) fn run_seeded_trampoline_force_close_reorg_probe(
        &mut self,
        seed: u64,
    ) -> Result<Option<Hash256>> {
        use ckb_types::core::tx_pool::TxStatus;
        use fnn::fiber::channel::ChannelActorStateStore;
        use rand::seq::IndexedRandom;
        use rand::Rng;

        let mut rng = domain_rng(seed, b"trampfc0");

        let n_peers = self.runtime.peers.len();
        let mut triples = Vec::new();
        for payer in 0..n_peers {
            if !self.runtime.node_available(payer) {
                continue;
            }
            for relay in 0..n_peers {
                if relay == payer
                    || !self.runtime.node_available(relay)
                    || !self.runtime.link(payer, relay)
                {
                    continue;
                }
                for payee in 0..n_peers {
                    if payee == payer
                        || payee == relay
                        || !self.runtime.node_available(payee)
                        || !self.runtime.link(relay, payee)
                    {
                        continue;
                    }
                    triples.push((payer, relay, payee));
                }
            }
        }
        let Some(&(payer, relay, payee)) = triples.choose(&mut rng) else {
            return Ok(None);
        };

        let close_upstream = rng.random_bool(0.5);
        let crash_relay = rng.random_bool(0.6);
        let preimage = Hash256::from(rng.random::<[u8; 32]>());
        let payment: Hash256 = HashAlgorithm::CkbHash.hash(preimage).into();

        self.start_watchtowers([payer, relay])?;
        self.start_watchtowers([relay, payee])?;
        self.drain_external_watchtowers()?;
        let upstream_edge = self.public_edge(payer, relay, super::FUNDING_AMOUNT, 0)?;
        let downstream_edge = self.public_edge(relay, payee, super::FUNDING_AMOUNT, 0)?;
        let upstream = upstream_edge.channel;
        let downstream = downstream_edge.channel;
        self.step()?;

        let amount = 700 * 100_000_000;
        let payee_key = fnn::fiber::Privkey::from([(payee + 1) as u8; 32]);
        let invoice = InvoiceBuilder::new(Currency::Fibd)
            .amount(Some(amount))
            .payment_hash(payment)
            .payee_pub_key(self.runtime.peers[payee].into())
            .allow_trampoline_routing(true)
            .build_with_sign(|msg| {
                secp256k1::SECP256K1.sign_ecdsa_recoverable(msg, &payee_key.0)
            })?;
        let mut add = self.runtime.request(payee, |reply| {
            FiberActorCommand::AddInvoice(invoice.clone(), None, reply)
        })?;
        self.until("trampoline-fc-reorg add hold invoice", |_| {
            receive(&mut add)?.transpose().map_err(Into::into)
        })?;

        let sent = self.pay(
            payer,
            fnn::fiber::payment::SendPaymentCommand {
                invoice: Some(invoice.to_string()),
                trampoline_hops: Some(vec![self.runtime.peers[relay]]),
                max_fee_amount: Some(50 * 100_000_000),
                ..Default::default()
            },
        )?;
        ensure!(sent == payment, "trampoline-fc-reorg payment hash mismatch");

        let (actual_upstream, actual_up_peer, actual_downstream, actual_down_peer) =
            self.until(
                "trampoline-fc-reorg hold TLC reaches payee and commits on relay",
                |s| {
                    let received = s.runtime.store(payee)?.get_invoice_status(&payment)
                        == Some(CkbInvoiceStatus::Received);
                    if !received {
                        return Ok(None);
                    }
                    let relay_store = s.runtime.store(relay)?;
                    let mut found_up = None;
                    let mut found_down = None;
                    for (_, ch_id, _) in relay_store.get_channel_states(None) {
                        let Some(st) = s.runtime.channel(relay, &ch_id) else {
                            continue;
                        };
                        let has_up =
                            st.tlc_state.received_tlcs.tlcs.iter().any(|tlc| {
                                tlc.payment_hash == payment && tlc.removed_reason.is_none()
                            });
                        let has_down =
                            st.tlc_state.offered_tlcs.tlcs.iter().any(|tlc| {
                                tlc.payment_hash == payment && tlc.removed_reason.is_none()
                            });
                        if !has_up && !has_down {
                            continue;
                        }
                        if st.tlc_state.waiting_ack {
                            return Ok(None);
                        }
                        let Some(peer_idx) =
                            s.runtime.peers.iter().position(|p| *p == st.remote_pubkey)
                        else {
                            continue;
                        };
                        if s.runtime
                            .channel(peer_idx, &ch_id)
                            .is_none_or(|peer_st| peer_st.tlc_state.waiting_ack)
                        {
                            return Ok(None);
                        }
                        if has_up {
                            found_up = Some((ch_id, peer_idx));
                        }
                        if has_down {
                            found_down = Some((ch_id, peer_idx));
                        }
                    }
                    Ok(found_up
                        .zip(found_down)
                        .map(|((up_ch, up_peer), (down_ch, down_peer))| {
                            (up_ch, up_peer, down_ch, down_peer)
                        }))
                },
            )?;
        self.drain_external_watchtowers()?;
        self.start_watchtowers([actual_up_peer, relay])?;
        self.start_watchtowers([relay, actual_down_peer])?;

        let (closed_ch, closed_pair, surviving_ch, surviving_pair) = if close_upstream {
            (
                actual_upstream,
                [actual_up_peer, relay],
                actual_downstream,
                [relay, actual_down_peer],
            )
        } else {
            (
                actual_downstream,
                [relay, actual_down_peer],
                actual_upstream,
                [actual_up_peer, relay],
            )
        };
        let relay_surviving_balance_before = self
            .runtime
            .channel(relay, &surviving_ch)
            .context("trampoline-fc-reorg missing surviving channel on relay before settle")?
            .get_local_balance();
        let commitment = self.confirm_force_close(closed_ch, closed_pair[0], closed_pair[1])?;

        // Settle the hold invoice on payee so preimage propagates (off-chain on downstream if
        // upstream closed, or on-chain via payee's watchtower if downstream closed).
        let mut settle = self.runtime.request(payee, |reply| {
            FiberActorCommand::SettleInvoice(payment, preimage, reply)
        })?;
        self.until("trampoline-fc-reorg payee settles hold invoice", |_| {
            receive(&mut settle)?.transpose().map_err(Into::into)
        })?;
        self.drain_external_watchtowers()?;
        self.advance_clock_by(10_000);

        let first_spend = self.until(
            "trampoline-fc-reorg initial on-chain settlement confirms",
            |s| {
                if s.runtime.elapsed().as_millis().is_multiple_of(25) {
                    s.watchtower_check(closed_pair[0])?;
                    s.watchtower_check(closed_pair[1])?;
                }
                if !s.runtime.chain.commitment_settled(commitment) {
                    return Ok(None);
                }
                Ok(s.runtime.chain.commitment_spend(commitment))
            },
        )?;
        let first_block = match self.runtime.chain.tx_status(first_spend) {
            Some(TxStatus::Committed(block_num, ..)) => block_num,
            other => anyhow::bail!(
                "trampoline-fc-reorg expected first settlement {first_spend} Committed, got {other:?}"
            ),
        };

        // 1-block reorg: evict all confirmed settlement txs descending from `commitment` while
        // keeping `commitment` confirmed on chain.
        let mut settlement_chain = Vec::new();
        let mut cursor = first_spend;
        loop {
            settlement_chain.push(cursor);
            let next_spend = self
                .runtime
                .chain
                .confirmed_spend(&ckb_types::packed::OutPoint::new(cursor.into(), 0));
            match next_spend {
                Some(next) if next != cursor => cursor = next,
                _ => break,
            }
        }
        for tx_hash in settlement_chain.iter().rev() {
            let reorged = self.runtime.chain.reorg_and_evict_tx(*tx_hash);
            ensure!(
                reorged,
                "trampoline-fc-reorg failed to evict settlement tx {tx_hash}"
            );
        }
        ensure!(
            matches!(
                self.runtime.chain.tx_status(commitment),
                Some(TxStatus::Committed(..))
            ),
            "trampoline-fc-reorg commitment {commitment} must remain confirmed after settlement reorg"
        );
        ensure!(
            self.runtime.chain.commitment_spend(commitment).is_none()
                && !self.runtime.chain.commitment_settled(commitment),
            "trampoline-fc-reorg commitment cell must be live immediately after settlement reorg"
        );

        if crash_relay {
            self.runtime.crash(relay);
            self.step()?;
            self.runtime.restart(relay);
            self.until("trampoline-fc-reorg relay restarted", |s| {
                Ok(s.runtime.node_available(relay).then_some(()))
            })?;
            self.start_watchtowers([actual_up_peer, relay])?;
            self.start_watchtowers([relay, actual_down_peer])?;
            self.wait_all_ready_channels_reestablished("trampoline-fc-reorg")?;
        }

        // Advance slightly (well below 30m WATCHTOWER_HOLD_MS) to verify immediate held-cell
        // release on reorg and watchtower resweep on a new canonical block.
        self.advance_clock_by(10_000);
        let reswept_spend = self.finish_onchain_close(closed_pair, closed_ch, commitment)?;
        let reswept_block = match self.runtime.chain.tx_status(reswept_spend) {
            Some(TxStatus::Committed(block_num, ..)) => block_num,
            other => anyhow::bail!(
                "trampoline-fc-reorg expected reswept settlement {reswept_spend} Committed, got {other:?}"
            ),
        };
        ensure!(
            reswept_spend != first_spend || reswept_block > first_block,
            "trampoline-fc-reorg settlement was not re-confirmed on a new canonical block: first=({first_spend}@{first_block}) reswept=({reswept_spend}@{reswept_block})"
        );
        ensure!(
            self.runtime.chain.commitment_settled(commitment),
            "trampoline-fc-reorg commitment {commitment} not settled after resweep"
        );
        // Cryptographic proof that the on-chain HTLC on `closed_ch` was genuinely claimed with
        // `preimage` (rules out force-closing an empty channel while settling off-chain).
        let settlements = self.runtime.chain.commitment_settlements(commitment);
        let preimage_claimed_onchain = settlements.iter().any(|tx_hash| {
            self.runtime
                .chain
                .confirmed_transaction(*tx_hash)
                .is_some_and(|tx| {
                    tx.witnesses().into_iter().any(|witness| {
                        witness
                            .raw_data()
                            .windows(32)
                            .any(|chunk| chunk == preimage.as_ref())
                    })
                })
        });
        ensure!(
            preimage_claimed_onchain,
            "trampoline-fc-reorg expected on-chain settlement witness containing preimage {preimage} for commitment {commitment}"
        );

        self.until(
            "trampoline-fc-reorg payer and payee reconcile to Success/Paid",
            |s| {
                if s.runtime.elapsed().as_millis().is_multiple_of(50) {
                    s.scan_onchain([payer, relay, payee])?;
                    if actual_up_peer != payer {
                        s.scan_onchain([actual_up_peer])?;
                    }
                    if actual_down_peer != payee {
                        s.scan_onchain([actual_down_peer])?;
                    }
                }
                let ok_payer =
                    s.runtime.payment_status(payer, payment) == Some(PaymentStatus::Success);
                let ok_payee = s.runtime.store(payee)?.get_invoice_status(&payment)
                    == Some(CkbInvoiceStatus::Paid);
                let surviving_idle = surviving_pair.into_iter().all(|n| {
                    s.runtime
                        .channel(n, &surviving_ch)
                        .is_some_and(|st| !st.any_tlc_pending() && !st.tlc_state.waiting_ack)
                });
                Ok((ok_payer && ok_payee && surviving_idle).then_some(()))
            },
        )?;
        let relay_surviving_balance_after = self
            .runtime
            .channel(relay, &surviving_ch)
            .context("trampoline-fc-reorg missing surviving channel on relay after settle")?
            .get_local_balance();
        if close_upstream {
            ensure!(
                relay_surviving_balance_before.saturating_sub(relay_surviving_balance_after)
                    >= amount,
                "trampoline-fc-reorg relay downstream balance did not decrease by >= {amount}: before={relay_surviving_balance_before} after={relay_surviving_balance_after}"
            );
        } else {
            ensure!(
                relay_surviving_balance_after.saturating_sub(relay_surviving_balance_before)
                    >= amount,
                "trampoline-fc-reorg relay upstream balance did not increase by >= {amount}: before={relay_surviving_balance_before} after={relay_surviving_balance_after}"
            );
        }
        let _ = (upstream, downstream);
        self.wait_payment_actor(payer)?;
        self.drain_external_watchtowers()?;
        crate::oracle::WatchtowerWatchSetOracle::audit(&self.runtime)?;
        crate::oracle::ConsistencyOracle::audit(
            &self.runtime,
            &[(
                crate::oracle::Endpoint::Public(payer),
                crate::oracle::Endpoint::Public(payee),
                payment,
            )],
            &[(
                crate::oracle::Endpoint::Public(closed_pair[0]),
                crate::oracle::Endpoint::Public(closed_pair[1]),
                closed_ch,
            )],
        )?;
        for node in [payer, relay, payee] {
            let store = self.runtime.store(node)?;
            fnn::simulation::verify_payment_hash_index(&store)
                .map_err(|err| anyhow::anyhow!("{} payment-hash index: {err}", NAMES[node]))?;
        }

        self.coverage.hit("chaos_trampoline_force_close_reorg");
        self.coverage.hit(if close_upstream {
            "chaos_trampoline_fc_upstream"
        } else {
            "chaos_trampoline_fc_downstream"
        });
        self.runtime.note(format_args!(
            "trampoline-fc-reorg passed: {}->{}->{} closed={} crash_relay={} first={first_spend}@{first_block} reswept={reswept_spend}@{reswept_block}",
            NAMES[payer],
            NAMES[relay],
            NAMES[payee],
            if close_upstream { "upstream" } else { "downstream" },
            crash_relay,
        ));
        Ok(Some(closed_ch))
    }

    /// Seeded random-swarm probe exercising public multi-hop **Trampoline MPP (2+ shards)**
    /// (`payer -> relay => [shard_0, shard_1] => payee`) combined with hybrid on-chain/off-chain
    /// settlement: force-close ONLY one downstream shard's channel (`shard_0`), then 50/50 either
    /// settle the hold invoice on `payee` (`SettleInvoice`: `shard_1` off-chain + `shard_0`
    /// on-chain preimage claim) or cancel it (`CancelInvoice`: `shard_1` off-chain fail +
    /// `shard_0` on-chain timeout), evict `shard_0`'s settlement via a 1-block reorg, optionally
    /// crash & restart `relay`, and verify immediate held-cell release + canonical resweep +
    /// end-to-end balance/index/consistency oracles.
    pub(super) fn run_seeded_trampoline_mpp_force_close_reorg_probe(
        &mut self,
        seed: u64,
    ) -> Result<Option<Hash256>> {
        use ckb_types::core::tx_pool::TxStatus;
        use fnn::fiber::channel::ChannelActorStateStore;
        use rand::seq::IndexedRandom;
        use rand::Rng;

        let mut rng = domain_rng(seed, b"trampmpp");
        let profile = super::faults::FaultProfile::from_seed(seed);
        let trigger_prob = if matches!(
            profile,
            super::faults::FaultProfile::ChainReorgStress
                | super::faults::FaultProfile::RelayCrashStorm
        ) {
            0.75
        } else {
            0.4
        };
        if !rng.random_bool(trigger_prob) {
            return Ok(None);
        }

        let n_peers = self.runtime.peers.len();
        let mut triples = Vec::new();
        for payer in 0..n_peers {
            if !self.runtime.node_available(payer) {
                continue;
            }
            for relay in 0..n_peers {
                if relay == payer
                    || !self.runtime.node_available(relay)
                    || !self.runtime.link(payer, relay)
                {
                    continue;
                }
                for payee in 0..n_peers {
                    if payee == payer
                        || payee == relay
                        || !self.runtime.node_available(payee)
                        || !self.runtime.link(relay, payee)
                    {
                        continue;
                    }
                    triples.push((payer, relay, payee));
                }
            }
        }
        let Some(&(payer, relay, payee)) = triples.choose(&mut rng) else {
            return Ok(None);
        };

        let crash_relay = rng.random_bool(0.6);
        let settle_with_preimage = rng.random_bool(0.5);
        let preimage = Hash256::from(rng.random::<[u8; 32]>());
        let payment: Hash256 = HashAlgorithm::CkbHash.hash(preimage).into();
        let payment_secret = Hash256::from(rng.random::<[u8; 32]>());

        // Size the 2 fresh downstream CKB channels strictly above any existing CKB channel on
        // `relay` and set `amount = 1.5 * down_cap` so `relay`'s Trampoline router MUST split into
        // >= 2 MPP shards across distinct downstream channels.
        let max_existing_relay_balance = self
            .runtime
            .store(relay)?
            .get_active_channel_states(None)
            .into_iter()
            .filter_map(|(_, ch_id, _)| {
                self.runtime
                    .channel(relay, &ch_id)
                    .filter(|st| st.funding_udt_type_script.is_none())
                    .map(|st| st.get_local_balance())
            })
            .max()
            .unwrap_or(0);
        let Some(down_cap) = max_existing_relay_balance
            .checked_add(super::FUNDING_AMOUNT)
            .map(|cap| cap.max(super::FUNDING_AMOUNT * 2))
        else {
            return Ok(None);
        };
        let Some(amount) = down_cap.checked_mul(3).map(|v| v / 2) else {
            return Ok(None);
        };
        let Some(up_cap) = down_cap
            .checked_mul(2)
            .and_then(|v| v.checked_add(super::FUNDING_AMOUNT))
        else {
            return Ok(None);
        };
        const RESERVE_HEADROOM: u128 = 1_000 * 100_000_000;
        if up_cap
            .checked_add(RESERVE_HEADROOM)
            .is_none_or(|total| total > u128::from(u64::MAX))
        {
            return Ok(None);
        }

        self.start_watchtowers([payer, relay])?;
        self.start_watchtowers([relay, payee])?;
        self.drain_external_watchtowers()?;
        let _upstream_edge = self.public_edge(payer, relay, up_cap, 0)?;
        let _down_edge_1 = self.public_edge(relay, payee, down_cap, 0)?;
        let _down_edge_2 = self.public_edge(relay, payee, down_cap, 0)?;
        self.step()?;

        let payee_key = fnn::fiber::Privkey::from([(payee + 1) as u8; 32]);
        let invoice = InvoiceBuilder::new(Currency::Fibd)
            .amount(Some(amount))
            .payment_hash(payment)
            .payment_secret(payment_secret)
            .payee_pub_key(self.runtime.peers[payee].into())
            .allow_mpp(true)
            .allow_trampoline_routing(true)
            .build_with_sign(|msg| {
                secp256k1::SECP256K1.sign_ecdsa_recoverable(msg, &payee_key.0)
            })?;
        let mut add = self.runtime.request(payee, |reply| {
            FiberActorCommand::AddInvoice(invoice.clone(), None, reply)
        })?;
        self.until("trampoline-mpp-fc-reorg add hold invoice", |_| {
            receive(&mut add)?.transpose().map_err(Into::into)
        })?;

        let sent = self.pay(
            payer,
            fnn::fiber::payment::SendPaymentCommand {
                invoice: Some(invoice.to_string()),
                trampoline_hops: Some(vec![self.runtime.peers[relay]]),
                max_fee_amount: Some(amount / 10),
                ..Default::default()
            },
        )?;
        ensure!(
            sent == payment,
            "trampoline-mpp-fc-reorg payment hash mismatch"
        );

        // Resolve the actual upstream channel(s) and >= 2 distinct downstream shard channels on
        // `relay` carrying committed TLCs for `payment`.
        let (actual_upstreams, actual_downstreams) =
            self.until(
                "trampoline-mpp-fc-reorg 2+ MPP shards reach payee and commit on relay",
                |s| {
                    let received = s.runtime.store(payee)?.get_invoice_status(&payment)
                        == Some(CkbInvoiceStatus::Received);
                    if !received {
                        return Ok(None);
                    }
                    let relay_store = s.runtime.store(relay)?;
                    let mut ups = Vec::new();
                    let mut downs = Vec::new();
                    for (_, ch_id, _) in relay_store.get_channel_states(None) {
                        let Some(st) = s.runtime.channel(relay, &ch_id) else {
                            continue;
                        };
                        let has_up =
                            st.tlc_state.received_tlcs.tlcs.iter().any(|tlc| {
                                tlc.payment_hash == payment && tlc.removed_reason.is_none()
                            });
                        let has_down =
                            st.tlc_state.offered_tlcs.tlcs.iter().any(|tlc| {
                                tlc.payment_hash == payment && tlc.removed_reason.is_none()
                            });
                        if !has_up && !has_down {
                            continue;
                        }
                        if st.tlc_state.waiting_ack {
                            return Ok(None);
                        }
                        let Some(peer_idx) =
                            s.runtime.peers.iter().position(|p| *p == st.remote_pubkey)
                        else {
                            continue;
                        };
                        if s.runtime
                            .channel(peer_idx, &ch_id)
                            .is_none_or(|peer_st| peer_st.tlc_state.waiting_ack)
                        {
                            return Ok(None);
                        }
                        if has_up {
                            ups.push((ch_id, peer_idx));
                        }
                        if has_down {
                            downs.push((ch_id, peer_idx));
                        }
                    }
                    if ups.is_empty() || downs.len() < 2 {
                        return Ok(None);
                    }
                    Ok(Some((ups, downs)))
                },
            )?;
        self.drain_external_watchtowers()?;
        for &(_, up_peer) in &actual_upstreams {
            self.start_watchtowers([up_peer, relay])?;
        }
        for &(_, down_peer) in &actual_downstreams {
            self.start_watchtowers([relay, down_peer])?;
        }

        // Snapshot relay's total upstream local balance before settling.
        let relay_upstream_balance_before: u128 = actual_upstreams
            .iter()
            .map(|(ch, _)| {
                self.runtime
                    .channel(relay, ch)
                    .map(|st| st.get_local_balance())
                    .unwrap_or(0)
            })
            .sum();

        // Force-close ONLY the first downstream shard channel; keep the remaining shard channel(s)
        // and upstream channel(s) open to exercise hybrid on-chain + off-chain Trampoline MPP!
        let (closed_ch, closed_down_peer) = actual_downstreams[0];
        let closed_pair = [relay, closed_down_peer];
        let surviving_downs = &actual_downstreams[1..];
        let relay_surviving_down_balance_before: u128 = surviving_downs
            .iter()
            .map(|(ch, _)| {
                self.runtime
                    .channel(relay, ch)
                    .map(|st| st.get_local_balance())
                    .unwrap_or(0)
            })
            .sum();
        let surviving_down_shard_sum: u128 = surviving_downs
            .iter()
            .map(|(ch, _)| {
                self.runtime
                    .channel(relay, ch)
                    .map(|st| {
                        st.tlc_state
                            .offered_tlcs
                            .tlcs
                            .iter()
                            .filter(|tlc| {
                                tlc.payment_hash == payment && tlc.removed_reason.is_none()
                            })
                            .map(|tlc| tlc.amount)
                            .sum::<u128>()
                    })
                    .unwrap_or(0)
            })
            .sum();
        ensure!(
            surviving_down_shard_sum > 0,
            "trampoline-mpp-fc-reorg expected positive committed shard sum on surviving downstream channel(s)"
        );
        let closed_shard_expiry = self
            .runtime
            .channel(relay, &closed_ch)
            .and_then(|st| {
                st.tlc_state
                    .offered_tlcs
                    .tlcs
                    .iter()
                    .filter(|tlc| tlc.payment_hash == payment && tlc.removed_reason.is_none())
                    .map(|tlc| tlc.expiry)
                    .max()
            })
            .context("trampoline-mpp-fc-reorg missing committed shard TLC on closed_ch")?;
        let commitment = self.confirm_force_close(closed_ch, closed_pair[0], closed_pair[1])?;

        if settle_with_preimage {
            // Settle the hold invoice on payee: surviving shard(s) settle off-chain while
            // `closed_ch`'s shard must be claimed on-chain by payee's watchtower.
            let mut settle = self.runtime.request(payee, |reply| {
                FiberActorCommand::SettleInvoice(payment, preimage, reply)
            })?;
            self.until("trampoline-mpp-fc-reorg payee settles hold invoice", |_| {
                receive(&mut settle)?.transpose().map_err(Into::into)
            })?;
            self.drain_external_watchtowers()?;
            self.advance_clock_by(10_000);
        } else {
            // Cancel the hold invoice on payee (failing surviving shard(s) off-chain) and advance
            // past `closed_shard_expiry` so `relay` times out `closed_ch`'s shard on-chain.
            let mut cancel = self.runtime.request(payee, |reply| {
                FiberActorCommand::CancelInvoice(payment, reply)
            })?;
            self.until("trampoline-mpp-fc-reorg payee cancels hold invoice", |_| {
                receive(&mut cancel)?.transpose().map_err(Into::into)
            })?;
            // Wait for off-chain `RemoveTlc` handshakes on surviving downstream channels to
            // settle before teleporting virtual wall-clock time forward; jumping >30s while
            // `waiting_ack == true` would legitimately trigger `PEER_CHANNEL_RESPONSE_TIMEOUT`.
            self.until(
                "trampoline-mpp-fc-reorg surviving downstream off-chain cancel settles",
                |s| {
                    let drained = surviving_downs.iter().all(|(ch, _)| {
                        [relay, payee].iter().all(|&node| {
                            s.runtime.channel(node, ch).is_some_and(|st| {
                                !st.any_tlc_pending() && !st.tlc_state.waiting_ack
                            })
                        })
                    });
                    Ok(drained.then_some(()))
                },
            )?;
            self.drain_external_watchtowers()?;
            self.advance_clock_past(closed_shard_expiry);
        }

        let first_spend = self.until(
            "trampoline-mpp-fc-reorg initial on-chain shard settlement confirms",
            |s| {
                if s.runtime.elapsed().as_millis().is_multiple_of(25) {
                    s.watchtower_check(closed_pair[0])?;
                    s.watchtower_check(closed_pair[1])?;
                }
                if !s.runtime.chain.commitment_settled(commitment) {
                    return Ok(None);
                }
                Ok(s.runtime.chain.commitment_spend(commitment))
            },
        )?;
        let first_block = match self.runtime.chain.tx_status(first_spend) {
            Some(TxStatus::Committed(block_num, ..)) => block_num,
            other => anyhow::bail!(
                "trampoline-mpp-fc-reorg expected first settlement {first_spend} Committed, got {other:?}"
            ),
        };

        // 1-block reorg: evict all confirmed settlement txs descending from `commitment` while
        // keeping `commitment` confirmed on chain.
        let mut settlement_chain = Vec::new();
        let mut cursor = first_spend;
        loop {
            settlement_chain.push(cursor);
            let next_spend = self
                .runtime
                .chain
                .confirmed_spend(&ckb_types::packed::OutPoint::new(cursor.into(), 0));
            match next_spend {
                Some(next) if next != cursor => cursor = next,
                _ => break,
            }
        }
        for tx_hash in settlement_chain.iter().rev() {
            let reorged = self.runtime.chain.reorg_and_evict_tx(*tx_hash);
            ensure!(
                reorged,
                "trampoline-mpp-fc-reorg failed to evict settlement tx {tx_hash}"
            );
        }
        ensure!(
            matches!(
                self.runtime.chain.tx_status(commitment),
                Some(TxStatus::Committed(..))
            ),
            "trampoline-mpp-fc-reorg commitment {commitment} must remain confirmed after settlement reorg"
        );
        ensure!(
            self.runtime.chain.commitment_spend(commitment).is_none()
                && !self.runtime.chain.commitment_settled(commitment),
            "trampoline-mpp-fc-reorg commitment cell must be live immediately after settlement reorg"
        );

        if crash_relay {
            self.runtime.crash(relay);
            self.step()?;
            self.runtime.restart(relay);
            self.until("trampoline-mpp-fc-reorg relay restarted", |s| {
                Ok(s.runtime.node_available(relay).then_some(()))
            })?;
            for &(_, up_peer) in &actual_upstreams {
                self.start_watchtowers([up_peer, relay])?;
            }
            for &(_, down_peer) in &actual_downstreams {
                self.start_watchtowers([relay, down_peer])?;
            }
            self.wait_all_ready_channels_reestablished("trampoline-mpp-fc-reorg")?;
        }

        // Advance slightly (well below 30m WATCHTOWER_HOLD_MS) to verify immediate held-cell
        // release on reorg and watchtower resweep on a new canonical block.
        self.advance_clock_by(10_000);
        let reswept_spend = self.finish_onchain_close(closed_pair, closed_ch, commitment)?;
        let reswept_block = match self.runtime.chain.tx_status(reswept_spend) {
            Some(TxStatus::Committed(block_num, ..)) => block_num,
            other => anyhow::bail!(
                "trampoline-mpp-fc-reorg expected reswept settlement {reswept_spend} Committed, got {other:?}"
            ),
        };
        ensure!(
            reswept_spend != first_spend || reswept_block > first_block,
            "trampoline-mpp-fc-reorg settlement was not re-confirmed on a new canonical block: first=({first_spend}@{first_block}) reswept=({reswept_spend}@{reswept_block})"
        );
        ensure!(
            self.runtime.chain.commitment_settled(commitment),
            "trampoline-mpp-fc-reorg commitment {commitment} not settled after resweep"
        );
        // Cryptographic proof of the on-chain settlement path: `preimage` must appear in the
        // canonical settlement witness iff `settle_with_preimage` is true (never on timeout).
        let settlements = self.runtime.chain.commitment_settlements(commitment);
        let preimage_claimed_onchain = settlements.iter().any(|tx_hash| {
            self.runtime
                .chain
                .confirmed_transaction(*tx_hash)
                .is_some_and(|tx| {
                    tx.witnesses().into_iter().any(|witness| {
                        witness
                            .raw_data()
                            .windows(32)
                            .any(|chunk| chunk == preimage.as_ref())
                    })
                })
        });
        ensure!(
            preimage_claimed_onchain == settle_with_preimage,
            "trampoline-mpp-fc-reorg on-chain preimage witness mismatch (expected={settle_with_preimage}, actual={preimage_claimed_onchain}) for commitment {commitment}"
        );

        self.until(
            "trampoline-mpp-fc-reorg payer, relay, and payee reconcile to terminal state",
            |s| {
                if s.runtime.elapsed().as_millis().is_multiple_of(50) {
                    s.scan_onchain([payer, relay, payee])?;
                    for &(_, p) in actual_upstreams.iter().chain(actual_downstreams.iter()) {
                        if p != payer && p != relay && p != payee {
                            s.scan_onchain([p])?;
                        }
                    }
                }
                let ok_payer = if settle_with_preimage {
                    s.runtime.payment_status(payer, payment) == Some(PaymentStatus::Success)
                } else {
                    s.runtime.payment_status(payer, payment) == Some(PaymentStatus::Failed)
                };
                let ok_payee = if settle_with_preimage {
                    s.runtime.store(payee)?.get_invoice_status(&payment)
                        == Some(CkbInvoiceStatus::Paid)
                } else {
                    matches!(
                        s.runtime.store(payee)?.get_invoice_status(&payment),
                        Some(CkbInvoiceStatus::Cancelled | CkbInvoiceStatus::Expired)
                    )
                };
                let up_idle = actual_upstreams.iter().all(|&(ch, p)| {
                    [relay, p].into_iter().all(|n| {
                        s.runtime.channel(n, &ch).is_some_and(|st| {
                            st.state == fnn::fiber::ChannelState::ChannelReady
                                && !st.any_tlc_pending()
                                && !st.tlc_state.waiting_ack
                        })
                    })
                });
                let down_idle = surviving_downs.iter().all(|&(ch, p)| {
                    [relay, p].into_iter().all(|n| {
                        s.runtime.channel(n, &ch).is_some_and(|st| {
                            st.state == fnn::fiber::ChannelState::ChannelReady
                                && !st.any_tlc_pending()
                                && !st.tlc_state.waiting_ack
                        })
                    })
                });
                Ok((ok_payer && ok_payee && up_idle && down_idle).then_some(()))
            },
        )?;
        let relay_upstream_balance_after: u128 = actual_upstreams
            .iter()
            .map(|(ch, _)| {
                self.runtime
                    .channel(relay, ch)
                    .map(|st| st.get_local_balance())
                    .unwrap_or(0)
            })
            .sum();
        let relay_surviving_down_balance_after: u128 = surviving_downs
            .iter()
            .map(|(ch, _)| {
                self.runtime
                    .channel(relay, ch)
                    .map(|st| st.get_local_balance())
                    .unwrap_or(0)
            })
            .sum();
        if settle_with_preimage {
            ensure!(
                relay_upstream_balance_after.saturating_sub(relay_upstream_balance_before)
                    >= amount,
                "trampoline-mpp-fc-reorg relay upstream balance did not increase by >= {amount}: before={relay_upstream_balance_before} after={relay_upstream_balance_after}"
            );
            ensure!(
                relay_surviving_down_balance_before
                    .saturating_sub(relay_surviving_down_balance_after)
                    >= surviving_down_shard_sum,
                "trampoline-mpp-fc-reorg relay surviving downstream balance did not decrease by >= {surviving_down_shard_sum}: before={relay_surviving_down_balance_before} after={relay_surviving_down_balance_after}"
            );
        } else {
            ensure!(
                relay_upstream_balance_after == relay_upstream_balance_before,
                "trampoline-mpp-fc-reorg timeout path mutated relay upstream balance: before={relay_upstream_balance_before} after={relay_upstream_balance_after}"
            );
            ensure!(
                relay_surviving_down_balance_after == relay_surviving_down_balance_before,
                "trampoline-mpp-fc-reorg timeout path mutated relay surviving downstream balance: before={relay_surviving_down_balance_before} after={relay_surviving_down_balance_after}"
            );
        }

        self.wait_payment_actor(payer)?;
        self.drain_external_watchtowers()?;
        crate::oracle::WatchtowerWatchSetOracle::audit(&self.runtime)?;
        crate::oracle::ConsistencyOracle::audit(
            &self.runtime,
            &[(
                crate::oracle::Endpoint::Public(payer),
                crate::oracle::Endpoint::Public(payee),
                payment,
            )],
            &[(
                crate::oracle::Endpoint::Public(closed_pair[0]),
                crate::oracle::Endpoint::Public(closed_pair[1]),
                closed_ch,
            )],
        )?;
        for node in [payer, relay, payee] {
            let store = self.runtime.store(node)?;
            fnn::simulation::verify_payment_hash_index(&store)
                .map_err(|err| anyhow::anyhow!("{} payment-hash index: {err}", NAMES[node]))?;
        }

        self.coverage.hit("chaos_trampoline_mpp_force_close_reorg");
        self.coverage.hit(if settle_with_preimage {
            "chaos_trampoline_mpp_fc_settle"
        } else {
            "chaos_trampoline_mpp_fc_timeout"
        });
        self.runtime.note(format_args!(
            "trampoline-mpp-fc-reorg passed: {}->{}->{} path={} shards={} crash_relay={} first={first_spend}@{first_block} reswept={reswept_spend}@{reswept_block}",
            NAMES[payer],
            NAMES[relay],
            NAMES[payee],
            if settle_with_preimage { "settle" } else { "timeout" },
            actual_downstreams.len(),
            crash_relay,
        ));
        Ok(Some(closed_ch))
    }
}
