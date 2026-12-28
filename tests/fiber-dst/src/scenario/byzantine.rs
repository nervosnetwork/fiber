use anyhow::{ensure, Context, Result};
use ckb_types::prelude::Unpack;
use fnn::fiber::channel::{ChannelCommand, ChannelCommandWithId, ShutdownCommand};
use fnn::fiber::config::DEFAULT_FINAL_TLC_EXPIRY_DELTA;
use fnn::fiber::payment::{SendPaymentCommand, SendPaymentWithRouterCommand};
use fnn::fiber::{ChannelState, FiberActorCommand, Hash256, PaymentStatus, Privkey};
use fnn::fiber_types::{CloseFlags, HashAlgorithm, NodeId, RouterHop};
use fnn::invoice::{CkbInvoiceStatus, Currency, InvoiceBuilder};
use fnn::lsp::{LspPaymentDeliveryStore, LspServiceMessage};
use fnn::store::NodeNamespace;
use fnn::watchtower::WatchtowerStore;
use rand::seq::IndexedRandom;
use rand::Rng;

use crate::host::NAMES;
use crate::lsp::{LspTamperKind, WalletCommand};
use crate::oracle::{ConsistencyOracle, Endpoint, LivenessOracle};

use super::faults::Fault;
use super::funding::{Edge, OpeningFault};
use super::{receive, Driver, FUNDING_AMOUNT};

const TENANT_FUNDING_AMOUNT: u128 = 50_000 * 100_000_000;

impl Driver {
    /// Exercise Byzantine stale-commitment broadcast and full LSP/watchtower tamper resistance:
    /// - Probe 1: Broadcast a revoked local commitment transaction directly to chain and verify
    ///   that the counterparty's built-in watchtower autonomously executes a penalty sweep.
    /// - Probe 2: Exercise all 5 channel-side `LspTamperKind` variants against `SDK-0`, verifying
    ///   rejection with zero persistent store mutation and clean recovery on the next poll.
    /// - Probe 3: Force-close a hosted channel with a held TLC while `SDK-0` is offline, then
    ///   exercise all 3 watchtower external-funding `LspTamperKind` variants before verifying
    ///   clean self-funded on-chain settlement.
    pub(super) fn byzantine_stale_and_tamper(&mut self) -> Result<()> {
        let lsp_node = self.lsp_node()?;
        let mut tracked_payments: Vec<(Endpoint, Hash256)> = Vec::new();
        let mut tracked_deliveries: Vec<Hash256> = Vec::new();
        let mut audit_payments: Vec<(Endpoint, Endpoint, Hash256)> = Vec::new();

        // -------------------------------------------------------------------------
        // Probe 1: Revoked / Stale Commitment Broadcast -> Watchtower Penalty Sweep
        // -------------------------------------------------------------------------
        let victim = 2usize;
        self.start_watchtowers([0, victim])?;
        self.start_watchtowers([0, lsp_node])?;
        let ch_stale = self
            .open_between(0, victim, FUNDING_AMOUNT, 0, true, OpeningFault::None)?
            .channel;

        let pay1_amount = 2_000 * 100_000_000;
        let pay1_hash = self.pay(
            0,
            SendPaymentCommand {
                target_pubkey: Some(self.runtime.peers[victim]),
                amount: Some(pay1_amount),
                keysend: Some(true),
                max_parts: Some(1),
                ..Default::default()
            },
        )?;
        self.until("Probe 1 Pay #1 settles cleanly", |s| {
            let ok = s.runtime.payment_status(0, pay1_hash) == Some(PaymentStatus::Success);
            let idle = [0, victim].into_iter().all(|n| {
                s.runtime
                    .channel(n, &ch_stale)
                    .is_some_and(|st| !st.tlc_state.waiting_ack && !st.any_tlc_pending())
            });
            Ok((ok && idle).then_some(()))
        })?;
        self.wait_payment_actor(0)?;
        tracked_payments.push((Endpoint::Public(0), pay1_hash));

        // Snapshot Node 0's signed local commitment at this round before advancing state.
        let stale_tx = self.runtime.snapshot_commitment_tx(0, &ch_stale)?;
        let stale_commit_num = {
            let output = stale_tx
                .output(0)
                .context("stale commitment transaction missing output 0")?;
            let args = output.lock().args().raw_data();
            ensure!(
                args.len() >= 36,
                "unexpected stale commitment lock args length {}",
                args.len()
            );
            u64::from_be_bytes(args[28..36].try_into().expect("8-byte commitment number"))
        };

        // Advance the channel by another settled payment so `stale_tx` is revoked and Node 2's
        // watchtower receives the corresponding RevocationData.
        let pay2_amount = 3_000 * 100_000_000;
        let pay2_hash = self.pay(
            0,
            SendPaymentCommand {
                target_pubkey: Some(self.runtime.peers[victim]),
                amount: Some(pay2_amount),
                keysend: Some(true),
                max_parts: Some(1),
                ..Default::default()
            },
        )?;
        self.until("Probe 1 Pay #2 settles cleanly", |s| {
            let ok = s.runtime.payment_status(0, pay2_hash) == Some(PaymentStatus::Success);
            let idle = [0, victim].into_iter().all(|n| {
                s.runtime
                    .channel(n, &ch_stale)
                    .is_some_and(|st| !st.tlc_state.waiting_ack && !st.any_tlc_pending())
            });
            Ok((ok && idle).then_some(()))
        })?;
        self.wait_payment_actor(0)?;
        tracked_payments.push((Endpoint::Public(0), pay2_hash));

        self.until(
            "Node 2 watchtower persists revocation data for stale commitment",
            |s| {
                let towers = s
                    .runtime
                    .watchtowers
                    .as_ref()
                    .context("watchtower controls missing")?;
                let store = towers[victim].store.borrow();
                let has_revocation = store.as_ref().is_some_and(|store| {
                    store
                        .get_watch_channels_with_nodes()
                        .into_iter()
                        .find(|(owner, ch)| *owner == NodeId::local() && ch.channel_id == ch_stale)
                        .and_then(|(_, ch)| ch.revocation_data)
                        .is_some_and(|rev| rev.commitment_number >= stale_commit_num)
                });
                Ok(has_revocation.then_some(()))
            },
        )?;

        let node0_key = Privkey::from([1u8; 32]);
        let victim_key = Privkey::from([(victim + 1) as u8; 32]);
        let node0_wt_before = self
            .runtime
            .chain
            .watchtower_wallet_capacity(node0_key.clone());
        let victim_wt_before = self
            .runtime
            .chain
            .watchtower_wallet_capacity(victim_key.clone());
        let victim_shutdown_lock = self
            .runtime
            .channel(victim, &ch_stale)
            .context("missing victim ch_stale state")?
            .get_local_shutdown_script();

        let stale_hash = self.runtime.chain.submit_raw_transaction(stale_tx)?;
        self.runtime.note(format_args!(
            "Probe 1 broadcast revoked commitment channel={ch_stale} num={stale_commit_num} tx={stale_hash}"
        ));
        // Scan honest victim immediately so the revocation penalty sweep fires before any local delay.
        self.scan_onchain([victim])?;

        self.until(
            "watchtower penalty-sweeps revoked commitment and honest victim observes closed channel",
            |s| {
                if s.runtime.elapsed().as_millis().is_multiple_of(25) {
                    s.scan_onchain([victim])?;
                }
                let settled = s.runtime.chain.commitment_settled(stale_hash);
                let victim_closed = s.runtime.channel(victim, &ch_stale).is_some_and(|state| {
                    matches!(
                        state.state,
                        ChannelState::Closed(flags)
                            if flags.contains(CloseFlags::UNCOOPERATIVE_REMOTE)
                    ) && state
                        .shutdown_transaction_hash
                        .as_ref()
                        .map(|h| Hash256::from(h.clone()))
                        == Some(stale_hash)
                        && !state.is_waiting_onchain_settlement()
                });
                Ok((settled && victim_closed).then_some(()))
            },
        )?;

        let spend_hash = self
            .runtime
            .chain
            .commitment_spend(stale_hash)
            .context("missing penalty sweep spend for revoked commitment")?;
        let spend_tx = self
            .runtime
            .chain
            .confirmed_transaction(spend_hash)
            .context("missing confirmed penalty sweep transaction")?;
        let penalty_output = spend_tx
            .output(0)
            .context("penalty sweep transaction missing output 0")?;
        ensure!(
            penalty_output.lock() == victim_shutdown_lock,
            "penalty sweep output 0 did not pay to honest victim shutdown lock"
        );
        let penalty_gain = u128::from(Unpack::<u64>::unpack(&penalty_output.capacity()));
        ensure!(
            penalty_gain > FUNDING_AMOUNT + FUNDING_AMOUNT / 2,
            "victim sweep output {penalty_gain} too small for full revoked-commitment penalty sweep"
        );
        let witness0 = spend_tx
            .witnesses()
            .get(0)
            .context("penalty sweep missing commitment witness")?;
        let witness_bytes = witness0.raw_data();
        ensure!(
            witness_bytes.get(16) == Some(&0x00),
            "commitment spend witness did not use revocation unlock_count=0x00"
        );
        let node0_wt_after = self.runtime.chain.watchtower_wallet_capacity(node0_key);
        let victim_wt_after = self
            .runtime
            .chain
            .watchtower_wallet_capacity(victim_key.clone());
        let victim_fee_lock = crate::chain::SimulatedChain::wallet_lock_script(victim_key);
        let victim_funded_revocation = spend_tx.input_pts_iter().any(|input| {
            self.runtime
                .chain
                .confirmed_transaction(input.tx_hash().into())
                .and_then(|prev| {
                    prev.outputs()
                        .get(Unpack::<u32>::unpack(&input.index()) as usize)
                })
                .is_some_and(|out| out.lock() == victim_fee_lock)
        });
        ensure!(
            victim_funded_revocation,
            "honest victim watchtower did not fund the revocation tx: before={victim_wt_before} after={victim_wt_after}"
        );
        ensure!(
            node0_wt_after == node0_wt_before,
            "cheating Node 0 watchtower unexpectedly spent fee cells: before={node0_wt_before} after={node0_wt_after}"
        );
        self.coverage.hit("revoked_commitment_penalty_swept");
        self.runtime.note(format_args!(
            "Probe 1 passed: Node {victim} watchtower swept revoked commitment {stale_hash} gain={penalty_gain}"
        ));

        // -------------------------------------------------------------------------
        // Probe 2: Byzantine LSP Channel Signing Tampers + Zero-Mutation Store Oracle
        // -------------------------------------------------------------------------
        let ch_pub = self
            .open_between(0, lsp_node, FUNDING_AMOUNT, 0, true, OpeningFault::None)?
            .channel;
        self.wait_online(0, lsp_node, &ch_pub)?;
        self.wait_trampoline_ready(0, lsp_node)?;
        self.wait_wallet_online(0)?;

        let tenant_id = self.wallet_call(0, |reply| WalletCommand::Register { reply })?;
        let ch_hosted = self.wallet_call(0, |reply| WalletCommand::OpenChannel {
            funding_amount: TENANT_FUNDING_AMOUNT,
            reply,
        })?;
        self.wait_tenant_channel_online(&tenant_id, ch_hosted)?;

        // Seed SDK-0 with 5_000 CKB of inbound liquidity.
        let seed_pre = Hash256::from([0x60; 32]);
        let seed_hash: Hash256 = HashAlgorithm::CkbHash.hash(seed_pre).into();
        let seed_inv = self.wallet_call(0, |reply| WalletCommand::CreateHoldInvoice {
            amount: 5_000 * 100_000_000,
            payment_hash: seed_hash,
            preimage: seed_pre,
            reply,
        })?;
        let sent_seed = self.pay(
            0,
            SendPaymentCommand {
                invoice: Some(seed_inv.invoice_address),
                ..Default::default()
            },
        )?;
        ensure!(sent_seed == seed_hash);
        self.until("seed inbound payment reaches Received", |s| {
            Ok((s
                .wallet_invoice_status_from_store(&tenant_id, seed_hash)
                .unwrap_or(None)
                == Some(CkbInvoiceStatus::Received))
            .then_some(()))
        })?;
        self.wallet_call(0, |reply| WalletCommand::SettleInvoice {
            payment_hash: seed_hash,
            preimage: seed_pre,
            reply,
        })?;
        self.until("seed inbound payment settles cleanly", |s| {
            Ok(
                (s.runtime.payment_status(0, seed_hash) == Some(PaymentStatus::Success)
                    && s.wallet_invoice_status_from_store(&tenant_id, seed_hash)
                        .unwrap_or(None)
                        == Some(CkbInvoiceStatus::Paid))
                .then_some(()),
            )
        })?;
        self.wait_payment_actor(0)?;
        self.wait_tenant_idle(&tenant_id)?;
        tracked_payments.push((Endpoint::Public(0), seed_hash));
        tracked_deliveries.push(seed_hash);
        audit_payments.push((
            Endpoint::Public(0),
            Endpoint::Tenant(tenant_id.clone()),
            seed_hash,
        ));

        let channel_tampers = [
            LspTamperKind::CommitmentBalance { delta: 1 },
            LspTamperKind::ConsistentCommitmentBalance { delta: 1 },
            LspTamperKind::SettlementTlcAmount { delta: 1 },
            LspTamperKind::SettlementTlcExpiry { delta: 1_000 },
            LspTamperKind::DropFirstTlc,
            LspTamperKind::ExcessWitnessTlcCount,
            LspTamperKind::BadCommitmentNumber { delta: 1 },
        ];

        for (idx, kind) in channel_tampers.into_iter().enumerate() {
            let preimage = Hash256::from([0x61 + idx as u8; 32]);
            let payment_hash: Hash256 = HashAlgorithm::CkbHash.hash(preimage).into();
            let inv = self.wallet_call(0, |reply| WalletCommand::CreateHoldInvoice {
                amount: 500 * 100_000_000,
                payment_hash,
                preimage,
                reply,
            })?;

            let prev_rejections = self.runtime.wallets.borrow()[0].sdk_rejections_verified;
            self.runtime.wallets.borrow()[0]
                .sdk_policy
                .borrow_mut()
                .lsp_tamper = Some(kind);

            let sent = self.pay(
                0,
                SendPaymentCommand {
                    invoice: Some(inv.invoice_address),
                    ..Default::default()
                },
            )?;
            ensure!(sent == payment_hash);

            self.until(
                "SDK-0 rejects tampered channel signing payload with zero store mutation",
                |s| {
                    Ok(
                        (s.runtime.wallets.borrow()[0].sdk_rejections_verified > prev_rejections)
                            .then_some(()),
                    )
                },
            )?;
            ensure!(
                self.runtime.wallets.borrow()[0]
                    .sdk_policy
                    .borrow()
                    .lsp_tamper
                    .is_none(),
                "channel tamper {kind:?} was not consumed"
            );
            self.coverage.hit("lsp_channel_tamper_rejected");

            self.until(
                "tampered inbound payment recovers and commits on clean retry poll",
                |s| {
                    Ok((s
                        .wallet_invoice_status_from_store(&tenant_id, payment_hash)
                        .unwrap_or(None)
                        == Some(CkbInvoiceStatus::Received))
                    .then_some(()))
                },
            )?;
            self.wallet_call(0, |reply| WalletCommand::SettleInvoice {
                payment_hash,
                preimage,
                reply,
            })?;
            self.until(
                "inbound payment settles cleanly after channel tamper recovery",
                |s| {
                    Ok(
                        (s.runtime.payment_status(0, payment_hash) == Some(PaymentStatus::Success)
                            && s.wallet_invoice_status_from_store(&tenant_id, payment_hash)
                                .unwrap_or(None)
                                == Some(CkbInvoiceStatus::Paid))
                        .then_some(()),
                    )
                },
            )?;
            self.wait_payment_actor(0)?;
            self.wait_tenant_idle(&tenant_id)?;

            tracked_payments.push((Endpoint::Public(0), payment_hash));
            tracked_deliveries.push(payment_hash);
            audit_payments.push((
                Endpoint::Public(0),
                Endpoint::Tenant(tenant_id.clone()),
                payment_hash,
            ));
            self.runtime.note(format_args!(
                "Probe 2 channel tamper #{idx} ({kind:?}) rejected with zero store mutation and recovered cleanly"
            ));
        }

        // -------------------------------------------------------------------------
        // Probe 3: Byzantine LSP Watchtower External-Funding Tampers + Settlement
        // -------------------------------------------------------------------------
        let pre_wt = Hash256::from([0x70; 32]);
        let p_wt: Hash256 = HashAlgorithm::CkbHash.hash(pre_wt).into();
        let inv_wt = self.wallet_call(0, |reply| WalletCommand::CreateHoldInvoice {
            amount: 1_000 * 100_000_000,
            payment_hash: p_wt,
            preimage: pre_wt,
            reply,
        })?;
        let sent_wt = self.pay(
            0,
            SendPaymentCommand {
                invoice: Some(inv_wt.invoice_address),
                ..Default::default()
            },
        )?;
        ensure!(sent_wt == p_wt);
        self.until("Probe 3 hold TLC committed on hosted channel", |s| {
            Ok((s
                .wallet_invoice_status_from_store(&tenant_id, p_wt)
                .unwrap_or(None)
                == Some(CkbInvoiceStatus::Received))
            .then_some(()))
        })?;

        // Crash SDK-0 and force-close the hosted channel from LSP.
        self.runtime.crash_wallet(0);
        let shutdown_reply = self.runtime.request(lsp_node, |reply| {
            FiberActorCommand::ControlFiberChannel(ChannelCommandWithId {
                channel_id: ch_hosted,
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
        self.reply("LSP force close hosted tenant channel", shutdown_reply)?;
        let commitment = self.until("LSP force close confirmed on chain", |s| {
            Ok(s.runtime.channel(lsp_node, &ch_hosted).and_then(|state| {
                matches!(
                    state.state,
                    ChannelState::Closed(flags) if flags.contains(CloseFlags::UNCOOPERATIVE_LOCAL)
                )
                .then(|| state.shutdown_transaction_hash.clone().map(Hash256::from))
                .flatten()
            }))
        })?;
        self.runtime.note(format_args!(
            "Probe 3 LSP force-closed hosted channel {ch_hosted} commitment={commitment} while SDK-0 offline"
        ));

        // Advance virtual clock by ~1s (past commitment delay while keeping p_wt unexpired).
        self.advance_clock_past(self.clock_ms());

        // Restart SDK-0, arm the first watchtower tamper before registering the preimage so
        // every watchtower tamper fires before any clean signature can be submitted.
        self.runtime.restart_wallet(0);
        self.wait_wallet_online(0)?;

        let watchtower_tampers = [
            LspTamperKind::WatchtowerFeeDrain {
                extra_fee: 10_000_000,
            },
            LspTamperKind::WatchtowerWrongSince {
                since: 0x4000_0000_0000_0001,
            },
            LspTamperKind::WatchtowerWrongDestination,
        ];

        self.runtime.wallets.borrow()[0]
            .sdk_policy
            .borrow_mut()
            .lsp_tamper = Some(watchtower_tampers[0]);
        self.wallet_call(0, |reply| WalletCommand::CreateWatchPreimage {
            payment_hash: p_wt,
            preimage: pre_wt,
            reply,
        })?;

        for (idx, kind) in watchtower_tampers.into_iter().enumerate() {
            let expected_count = idx as u64 + 1;
            if idx > 0 {
                self.runtime.wallets.borrow()[0]
                    .sdk_policy
                    .borrow_mut()
                    .lsp_tamper = Some(kind);
            }
            self.until(
                "SDK-0 rejects tampered watchtower external-funding template with zero store mutation",
                |s| {
                    if s.runtime.elapsed().as_millis().is_multiple_of(50) {
                        s.scan_onchain([lsp_node])?;
                    }
                    Ok(
                        (s.runtime.wallets.borrow()[0].sdk_watchtower_rejections_verified
                            >= expected_count)
                            .then_some(()),
                    )
                },
            )?;
            ensure!(
                self.runtime.wallets.borrow()[0]
                    .sdk_policy
                    .borrow()
                    .lsp_tamper
                    .is_none(),
                "watchtower tamper {kind:?} was not consumed"
            );
            ensure!(
                self.runtime.wallets.borrow()[0].watchtower_sigs_applied == 0,
                "tampered watchtower template unexpectedly resulted in a submitted signature"
            );
            self.coverage.hit("lsp_watchtower_tamper_rejected");
            self.runtime.note(format_args!(
                "Probe 3 watchtower tamper #{idx} ({kind:?}) rejected with zero store mutation"
            ));
        }

        // Now let the clean watchtower poll self-fund, sign, and settle p_wt on-chain.
        let tenant_ctx = self
            .lsp_call(|reply| LspServiceMessage::GetTenantRpcContext(tenant_id.clone(), reply))?;
        self.until(
            "SDK-0 self-funds and settles p_wt TLC on-chain via watchtower after tamper rejections",
            |s| {
                if s.runtime.elapsed().as_millis().is_multiple_of(50) {
                    s.scan_onchain([lsp_node])?;
                    tenant_ctx.check_channels_shutdown();
                }
                let settled = s.runtime.chain.commitment_settled(commitment);
                let payer_ok = s.runtime.payment_status(0, p_wt) == Some(PaymentStatus::Success);
                let signed = s.runtime.wallets.borrow()[0].watchtower_sigs_applied >= 1;
                let lsp_closed = s.runtime.channel(lsp_node, &ch_hosted).is_some_and(|st| {
                    matches!(st.state, ChannelState::Closed(_))
                        && !st.is_waiting_onchain_settlement()
                });
                let tenant_closed = s
                    .tenant_channel_state(&tenant_id, ch_hosted)?
                    .is_some_and(|st| {
                        matches!(st.state, ChannelState::Closed(_))
                            && !st.is_waiting_onchain_settlement()
                    });
                let pub_drained = [0, lsp_node].into_iter().all(|node| {
                    s.runtime.channel(node, &ch_pub).is_some_and(|st| {
                        !st.tlc_state.waiting_ack && st.tlc_state.all_tlcs().next().is_none()
                    })
                });
                let delivery_final = s.runtime.store(lsp_node).ok().is_some_and(|store| {
                    let lsp_store = store.namespaced(NodeNamespace::lsp_metadata());
                    lsp_store
                        .list_lsp_payment_deliveries_by_payment_hash(&p_wt)
                        .map(|list| !list.is_empty() && list.iter().all(|d| d.status.is_final()))
                        .unwrap_or(false)
                });
                Ok((settled
                    && payer_ok
                    && signed
                    && lsp_closed
                    && tenant_closed
                    && pub_drained
                    && delivery_final)
                    .then_some(()))
            },
        )?;
        self.wait_payment_actor(0)?;
        self.wait_payment_actor(lsp_node)?;
        tracked_payments.push((Endpoint::Public(0), p_wt));
        tracked_deliveries.push(p_wt);

        // Final strict liveness & consistency audits.
        self.verify_lsp_indexes(&[0, lsp_node], std::slice::from_ref(&tenant_id))?;
        LivenessOracle::assert_converged(&self.runtime, &tracked_payments, &tracked_deliveries)?;
        ConsistencyOracle::audit(
            &self.runtime,
            &audit_payments,
            &[(
                Endpoint::Public(lsp_node),
                Endpoint::Tenant(tenant_id),
                ch_hosted,
            )],
        )?;
        self.runtime.note(format_args!(
            "byzantine_stale_and_tamper passed: {}",
            self.coverage.format_summary()
        ));
        Ok(())
    }

    /// Seeded Swarm chaos probe: broadcast a revoked local commitment transaction directly to
    /// `SimulatedChain` on a live mesh channel (optionally bouncing the victim node first) and
    /// verify the victim's watchtower autonomously executes a full revocation penalty sweep
    /// before `commitment_delay_epoch`, leaving the cheater with zero unentitled gain.
    pub(super) fn run_seeded_revoked_commitment_breach_probe(
        &mut self,
        seed: u64,
        edges: &[Edge],
        excluded: &[Hash256],
    ) -> Result<()> {
        let mut rng = crate::prng::SimPrng::from_seed(seed).fork("revoked_breach_probe");
        let min_payment = 100 * 100_000_000u128;

        // Collect online, idle candidate channels from the surviving mesh, preferring channels
        // that have already advanced past commitment number 2.
        let mut mature_candidates: Vec<(usize, usize, Hash256)> = Vec::new();
        let mut fresh_candidates: Vec<(usize, usize, Hash256)> = Vec::new();
        for edge in edges {
            if excluded.contains(&edge.channel)
                || !self
                    .runtime
                    .channel_online(edge.sender, edge.receiver, &edge.channel)
            {
                continue;
            }
            let Some(st_a) = self.runtime.channel(edge.sender, &edge.channel) else {
                continue;
            };
            let Some(st_b) = self.runtime.channel(edge.receiver, &edge.channel) else {
                continue;
            };
            if st_a.tlc_state.waiting_ack
                || st_a.any_tlc_pending()
                || st_b.tlc_state.waiting_ack
                || st_b.any_tlc_pending()
            {
                continue;
            }
            if st_a.get_local_balance() >= min_payment {
                if st_a.commitment_numbers.local > 2 {
                    mature_candidates.push((edge.sender, edge.receiver, edge.channel));
                } else {
                    fresh_candidates.push((edge.sender, edge.receiver, edge.channel));
                }
            } else if st_b.get_local_balance() >= min_payment {
                if st_b.commitment_numbers.local > 2 {
                    mature_candidates.push((edge.receiver, edge.sender, edge.channel));
                } else {
                    fresh_candidates.push((edge.receiver, edge.sender, edge.channel));
                }
            }
        }

        let (cheater, victim, ch) = if let Some(&picked) = mature_candidates.choose(&mut rng) {
            picked
        } else if let Some(&picked) = fresh_candidates.choose(&mut rng) {
            picked
        } else {
            let opened = self.open_between(0, 1, FUNDING_AMOUNT, 0, true, OpeningFault::None)?;
            self.wait_online(0, 1, &opened.channel)?;
            (0usize, 1usize, opened.channel)
        };

        self.start_watchtowers([cheater, victim])?;
        self.drain_external_watchtowers()?;
        let shared_tower = self.is_shared_external_watchtower();
        let victim_tower_idx = self.tower_server_index(victim);
        let victim_owner_id = self.tower_owner_node_id(victim);

        // Snapshot cheater's current signed local commitment AND exact byte-level SQLite disk
        // snapshot before advancing state. On 50% of eligible non-LSP seeds we perform a genuine
        // byte-level `DiskSnapshot` rollback of the cheater's SQLite files and let its real
        // `ChannelActor` broadcast the revoked commitment via `Shutdown { force: true }`.
        let stale_tx = self.runtime.snapshot_commitment_tx(cheater, &ch)?;
        let use_disk_rollback =
            self.runtime.lsp_node != Some(cheater) && rng.random_ratio(1, 2);
        let cheater_disk_snapshot = if use_disk_rollback {
            Some(
                self.runtime.disks[cheater]
                    .snapshot_disk()
                    .map_err(|e| anyhow::anyhow!("snapshot cheater disk for breach rollback: {e}"))?,
            )
        } else {
            None
        };
        let stale_output0 = stale_tx
            .output(0)
            .context("swarm revoked commitment missing output 0")?;
        let stale_capacity = u128::from(Unpack::<u64>::unpack(&stale_output0.capacity()));
        let stale_commit_num = {
            let args = stale_output0.lock().args().raw_data();
            ensure!(
                args.len() >= 36,
                "unexpected stale commitment lock args length {}",
                args.len()
            );
            u64::from_be_bytes(args[28..36].try_into().expect("8-byte commitment number"))
        };

        // Advance `ch` with a direct immediate payment so `stale_tx` becomes revoked and
        // `victim`'s watchtower persists the corresponding `RevocationData`.
        let funding = self
            .runtime
            .channel(cheater, &ch)
            .context("missing cheater channel state")?
            .get_funding_transaction_outpoint()
            .context("missing funding outpoint")?;
        let preimage = Hash256::from(rng.random::<[u8; 32]>());
        let payment_hash: Hash256 = HashAlgorithm::CkbHash.hash(preimage).into();
        let victim_key = Privkey::from([(victim + 1) as u8; 32]);
        let invoice = InvoiceBuilder::new(Currency::Fibd)
            .amount(Some(min_payment))
            .payment_hash(payment_hash)
            .payee_pub_key(self.runtime.peers[victim].into())
            .build_with_sign(|msg| {
                secp256k1::SECP256K1.sign_ecdsa_recoverable(msg, &victim_key.0)
            })?;
        let invoice_str = invoice.to_string();
        let mut add_reply = self.runtime.request(victim, |reply| {
            FiberActorCommand::AddInvoice(invoice, Some(preimage), reply)
        })?;
        self.until("swarm breach probe invoice recorded", |_| {
            receive(&mut add_reply)?.transpose().map_err(Into::into)
        })?;

        let pay_reply = self.runtime.request(cheater, |reply| {
            FiberActorCommand::SendPaymentWithRouter(
                SendPaymentWithRouterCommand {
                    invoice: Some(invoice_str),
                    router: vec![RouterHop {
                        target: self.runtime.peers[victim],
                        channel_outpoint: funding,
                        amount_received: min_payment,
                        incoming_tlc_expiry: DEFAULT_FINAL_TLC_EXPIRY_DELTA,
                    }],
                    ..Default::default()
                },
                reply,
            )
        })?;
        ensure!(
            self.reply("swarm breach advance payment", pay_reply)?
                .payment_hash
                == payment_hash
        );
        self.until("swarm breach advance payment settles cleanly", |s| {
            let ok =
                s.runtime.payment_status(cheater, payment_hash) == Some(PaymentStatus::Success);
            let idle = [cheater, victim].into_iter().all(|n| {
                s.runtime
                    .channel(n, &ch)
                    .is_some_and(|st| !st.tlc_state.waiting_ack && !st.any_tlc_pending())
            });
            Ok((ok && idle).then_some(()))
        })?;
        self.wait_payment_actor(cheater)?;

        self.until(
            "victim watchtower persists revocation data for swarm breach",
            |s| {
                let towers = s
                    .runtime
                    .watchtowers
                    .as_ref()
                    .context("watchtower controls missing")?;
                let store = towers[victim_tower_idx].store.borrow();
                let has_revocation = store.as_ref().is_some_and(|store| {
                    store
                        .get_watch_channels_with_nodes()
                        .into_iter()
                        .find(|(owner, item)| *owner == victim_owner_id && item.channel_id == ch)
                        .and_then(|(_, item)| item.revocation_data)
                        .is_some_and(|rev| rev.commitment_number >= stale_commit_num)
                });
                Ok(has_revocation.then_some(()))
            },
        )?;
        self.drain_external_watchtowers()?;

        // Randomly bounce the victim node before broadcasting the revoked commitment so Swarm
        // chaos exercises penalty-sweep recovery across watchtower/node restarts. Wait for
        // surviving channels on victim and cheater to finish `ReestablishChannelV2` before
        // broadcasting the out-of-band breach so neither sibling channels nor cheater's view of
        // `ch` (which `handle_remote_channel_shutdown` does not close on an out-of-band local
        // commitment) is left stuck in `reestablishing`.
        let bounced = rng.random_ratio(1, 2);
        if bounced {
            let crash = Fault::Crash(victim).inject(&mut self.runtime)?;
            for _ in 0..5 {
                self.step()?;
            }
            crash.heal(&mut self.runtime);
            self.until("victim node restarts after swarm breach bounce", |s| {
                Ok(s.runtime.node_available(victim).then_some(()))
            })?;
            self.start_watchtowers([victim, cheater])?;
            self.until(
                "victim and cheater finish reestablishing after swarm breach bounce",
                |s| {
                    use fnn::fiber::channel::ChannelActorStateStore;
                    for node in [victim, cheater] {
                        let any_reestablishing = s
                            .runtime
                            .store(node)?
                            .get_channel_states(None)
                            .into_iter()
                            .any(|(_, cid, _)| {
                                s.runtime.channel(node, &cid).is_some_and(|st| {
                                    !st.is_closed()
                                        && st.reestablishing
                                        && s.runtime
                                            .peers
                                            .iter()
                                            .position(|pk| *pk == st.remote_pubkey)
                                            .is_some_and(|peer| s.runtime.node_available(peer))
                                })
                            });
                        if any_reestablishing {
                            return Ok(None);
                        }
                    }
                    Ok(Some(()))
                },
            )?;
        }

        let cheater_key = Privkey::from([(cheater + 1) as u8; 32]);
        let victim_fee_key = if shared_tower {
            Privkey::from([0x57; 32])
        } else {
            Privkey::from([(victim + 1) as u8; 32])
        };
        let cheater_shutdown_lock = self
            .runtime
            .channel(cheater, &ch)
            .context("missing cheater channel state")?
            .get_local_shutdown_script();
        let victim_shutdown_lock = self
            .runtime
            .channel(victim, &ch)
            .context("missing victim channel state")?
            .get_local_shutdown_script();
        let cheater_lock_before = self.runtime.chain.lock_capacity(&cheater_shutdown_lock);
        let cheater_wt_before = self
            .runtime
            .chain
            .watchtower_wallet_capacity(cheater_key.clone());
        let victim_wt_before = self
            .runtime
            .chain
            .watchtower_wallet_capacity(victim_fee_key.clone());

        let stale_hash = if let Some(snapshot) = cheater_disk_snapshot {
            // Real byte-level stale-disk rollback breach: partition cheater from victim, crash
            // cheater, roll back its raw SQLite files via `restore_disk_snapshot`, restart cheater
            // from the stale disk bytes, and issue a real production `Shutdown { force: true }`
            // so cheater's own ChannelActor broadcasts the revoked commitment onto CKB.
            let part = Fault::Partition {
                from: cheater,
                to: victim,
                one_way: false,
            }
            .inject(&mut self.runtime)?;
            self.runtime.crash(cheater);
            for _ in 0..3 {
                self.step()?;
            }
            self.runtime.disks[cheater]
                .restore_disk_snapshot(&snapshot)
                .map_err(|e| anyhow::anyhow!("restore cheater stale disk snapshot: {e}"))?;
            self.runtime.invalidate_pre_crash_recovery_expectation(cheater);
            self.runtime.invalidate_shadow_node(cheater);
            self.runtime.restart(cheater);
            self.until("rolled-back cheater restarted online", |s| {
                Ok(s.runtime.node_available(cheater).then_some(()))
            })?;
            let ch_funding_tx = self
                .runtime
                .channel(cheater, &ch)
                .and_then(|st| st.get_funding_transaction_outpoint())
                .map(|op| Hash256::from(op.tx_hash()))
                .context("rolled-back cheater missing channel funding tx")?;
            let mut fc_reply = self.runtime.request(cheater, |reply| {
                FiberActorCommand::ControlFiberChannel(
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
            self.until("rolled-back cheater force-close accepted", |_| {
                receive(&mut fc_reply)?
                    .transpose()
                    .map_err(|e| anyhow::anyhow!("rolled-back cheater force-close: {e}"))
            })?;
            let broadcasted = self.until("rolled-back cheater revoked commitment confirmed", |s| {
                Ok(s.runtime.chain.funding_spend(ch_funding_tx))
            })?;
            part.heal(&mut self.runtime);
            self.coverage.hit("swarm_disk_snapshot_rollback_breach_swept");
            broadcasted
        } else {
            self.runtime.chain.submit_raw_transaction(stale_tx)?
        };
        self.runtime.note(format_args!(
            "swarm revoked-commitment breach {}->{} channel={ch} num={stale_commit_num} bounced={bounced} shared={shared_tower} tx={stale_hash}",
            NAMES[cheater], NAMES[victim]
        ));

        // Scan honest victim immediately so the revocation penalty sweep executes before
        // `commitment_delay_epoch` elapses.
        self.scan_onchain([victim])?;
        self.until(
            "victim watchtower penalty-sweeps revoked commitment in swarm chaos",
            |s| {
                if s.runtime.elapsed().as_millis().is_multiple_of(25) {
                    s.scan_onchain([victim])?;
                }
                let settled = s.runtime.chain.commitment_settled(stale_hash);
                let victim_closed = s.runtime.channel(victim, &ch).is_some_and(|state| {
                    matches!(
                        state.state,
                        ChannelState::Closed(flags)
                            if flags.contains(CloseFlags::UNCOOPERATIVE_REMOTE)
                    ) && state
                        .shutdown_transaction_hash
                        .as_ref()
                        .map(|h| Hash256::from(h.clone()))
                        == Some(stale_hash)
                        && !state.is_waiting_onchain_settlement()
                });
                Ok((settled && victim_closed).then_some(()))
            },
        )?;

        let spend_hash = self
            .runtime
            .chain
            .commitment_spend(stale_hash)
            .context("missing penalty sweep spend for swarm revoked commitment")?;
        let spend_tx = self
            .runtime
            .chain
            .confirmed_transaction(spend_hash)
            .context("missing confirmed penalty sweep transaction")?;
        let penalty_output = spend_tx
            .output(0)
            .context("penalty sweep transaction missing output 0")?;
        ensure!(
            penalty_output.lock() == victim_shutdown_lock,
            "swarm penalty sweep output 0 did not pay to honest victim shutdown lock"
        );
        let penalty_gain = u128::from(Unpack::<u64>::unpack(&penalty_output.capacity()));
        ensure!(
            penalty_gain + 100_000_000 >= stale_capacity,
            "swarm victim penalty sweep output {penalty_gain} too small for commitment capacity {stale_capacity}"
        );
        let witness0 = spend_tx
            .witnesses()
            .get(0)
            .context("swarm penalty sweep missing commitment witness")?;
        ensure!(
            witness0.raw_data().get(16) == Some(&0x00),
            "swarm penalty sweep witness did not use revocation unlock_count=0x00"
        );
        let cheater_lock_after = self.runtime.chain.lock_capacity(&cheater_shutdown_lock);
        if cheater_shutdown_lock != victim_shutdown_lock {
            ensure!(
                cheater_lock_after <= cheater_lock_before,
                "cheater gained unentitled funds from revoked commitment: before={cheater_lock_before} after={cheater_lock_after}"
            );
        }
        let cheater_wt_after = self.runtime.chain.watchtower_wallet_capacity(cheater_key);
        let victim_wt_after = self
            .runtime
            .chain
            .watchtower_wallet_capacity(victim_fee_key.clone());
        let victim_fee_lock = crate::chain::SimulatedChain::wallet_lock_script(victim_fee_key);
        let victim_funded_revocation = spend_tx.input_pts_iter().any(|input| {
            self.runtime
                .chain
                .confirmed_transaction(input.tx_hash().into())
                .and_then(|prev| {
                    prev.outputs()
                        .get(Unpack::<u32>::unpack(&input.index()) as usize)
                })
                .is_some_and(|out| out.lock() == victim_fee_lock)
        });
        ensure!(
            victim_funded_revocation,
            "honest victim watchtower did not fund the revocation tx: before={victim_wt_before} after={victim_wt_after}"
        );
        ensure!(
            cheater_wt_after == cheater_wt_before,
            "cheating node watchtower unexpectedly spent or received funds: before={cheater_wt_before} after={cheater_wt_after}"
        );
        if use_disk_rollback {
            // Re-scan the rolled-back cheater so its local ChannelActor observes the confirmed
            // revocation sweep and clears `WAITING_ONCHAIN_SETTLEMENT` before global liveness checks.
            self.scan_onchain([cheater])?;
            self.until(
                "rolled-back cheater observes revocation sweep and clears settlement wait",
                |s| {
                    if s.runtime.elapsed().as_millis().is_multiple_of(25) {
                        s.scan_onchain([cheater])?;
                    }
                    Ok(s.runtime
                        .channel(cheater, &ch)
                        .is_some_and(|st| {
                            matches!(st.state, ChannelState::Closed(_))
                                && !st.is_waiting_onchain_settlement()
                        })
                        .then_some(()))
                },
            )?;
        }

        // Run on-chain scans on both nodes so both victim and cheater observe both the
        // commitment confirmation and its penalty-sweep settlement, and verify no surviving
        // online channel on victim or cheater is left reestablishing.
        self.scan_onchain([cheater, victim])?;
        self.until(
            "victim and cheater observe revoked-commitment settlement",
            |s| {
                if s.runtime.elapsed().as_millis().is_multiple_of(50) {
                    s.scan_onchain([cheater, victim])?;
                }
                let settled = [cheater, victim].into_iter().all(|node| {
                    s.runtime.channel(node, &ch).is_some_and(|st| {
                        matches!(st.state, ChannelState::Closed(_))
                            && !st.is_waiting_onchain_settlement()
                    })
                });
                Ok(settled.then_some(()))
            },
        )?;
        if bounced || use_disk_rollback {
            self.until(
                "surviving channels on victim and cheater finish reestablishing",
                |s| {
                    use fnn::fiber::channel::ChannelActorStateStore;
                    for node in [victim, cheater] {
                        let any_reestablishing = s
                            .runtime
                            .store(node)?
                            .get_channel_states(None)
                            .into_iter()
                            .any(|(_, cid, _)| {
                                s.runtime.channel(node, &cid).is_some_and(|st| {
                                    !st.is_closed()
                                        && st.reestablishing
                                        && s.runtime
                                            .peers
                                            .iter()
                                            .position(|pk| *pk == st.remote_pubkey)
                                            .is_some_and(|peer| s.runtime.node_available(peer))
                                })
                            });
                        if any_reestablishing {
                            return Ok(None);
                        }
                    }
                    Ok(Some(()))
                },
            )?;
        }

        self.coverage.hit("swarm_revoked_commitment_penalty_swept");
        self.runtime.note(format_args!(
            "swarm revoked-commitment breach passed: {} swept {} gain={penalty_gain} spend={spend_hash}",
            NAMES[victim], stale_hash
        ));
        Ok(())
    }

    /// Seeded Swarm chaos probe (Track 2): Revoked Commitment Breach + 1-2 Block Reorg +
    /// Watchtower Penalty Re-Sweep across both CKB and SimpleUDT channels.
    ///
    /// Exercises:
    /// 1. Fresh CKB or SimpleUDT channel (50/50) advanced through 2+ payments to produce two
    ///    distinct revoked commitment states (`breach_tx_1`, `breach_tx_2`) plus a newer current
    ///    commitment.
    /// 2. Malicious peer broadcasts `breach_tx_1` -> confirmed on chain (block `H`).
    /// 3. Watchtower (local, external, or shared external) detects `breach_tx_1` and confirms
    ///    `penalty_tx_1` (block `H+1`).
    /// 4. Reorg:
    ///    - Variant A (1-block reorg on penalty tx): roll back & evict `penalty_tx_1`, advance
    ///      chain with an empty competing block -> Watchtower re-detects and re-sweeps
    ///      `breach_tx_1`.
    ///    - Variant B (2-block reorg swapping breach tx): roll back & evict BOTH `penalty_tx_1`
    ///      and `breach_tx_1`, confirm competing revoked `breach_tx_2` -> Watchtower detects
    ///      `breach_tx_2`, builds & confirms a new penalty sweep for `breach_tx_2`.
    /// 5. Strict assertions on canonical chain spend, exact CKB & SimpleUDT conservation, zero
    ///    cheater gain, and zero leaked TLCs / stuck watchtower state.
    pub(super) fn run_seeded_revoked_breach_reorg_probe(&mut self, seed: u64) -> Result<()> {
        use ckb_types::core::tx_pool::TxStatus;
        use ckb_types::packed::OutPoint;

        let mut rng = super::domain_rng(seed, b"brchrg02");
        let trigger = if super::faults::FaultProfile::from_seed(seed)
            == super::faults::FaultProfile::ChainReorgStress
        {
            rng.random_ratio(3, 4)
        } else {
            rng.random_bool(0.5)
        };
        if !trigger {
            return Ok(());
        }

        let use_udt = rng.random_bool(0.5);
        let swap_breach_variant = rng.random_bool(0.5);

        let mut pairs = Vec::new();
        let node_count = self.runtime.peers.len();
        for a in 0..node_count {
            if !self.runtime.node_available(a) {
                continue;
            }
            for b in (a + 1)..node_count {
                if self.runtime.node_available(b) && self.runtime.link(a, b) {
                    pairs.push((a, b));
                }
            }
        }
        let &(p0, p1) = pairs
            .choose(&mut rng)
            .context("revoked breach reorg probe needs a connected pair of available peers")?;
        let (cheater, victim) = if rng.random_bool(0.5) {
            (p0, p1)
        } else {
            (p1, p0)
        };

        self.start_watchtowers([cheater, victim])?;
        self.drain_external_watchtowers()?;

        let shared_tower = self.is_shared_external_watchtower();
        let victim_tower_idx = self.tower_server_index(victim);
        let victim_owner_id = self.tower_owner_node_id(victim);
        let tower_mode = self.tower(victim_tower_idx)?.mode;

        // Use explicit, distinct payout locks for cheater and victim (and distinct from the
        // watchtower fee-payer wallet lock) so CKB & SimpleUDT conservation and zero-cheater-gain
        // assertions are 100% exact without colliding on the default mock shutdown script.
        let mut cheater_payout_key_bytes = [0xc1u8; 32];
        cheater_payout_key_bytes[0] = (cheater + 1) as u8;
        let mut victim_payout_key_bytes = [0xc2u8; 32];
        victim_payout_key_bytes[0] = (victim + 1) as u8;
        let cheater_payout_lock = crate::chain::SimulatedChain::wallet_lock_script(Privkey::from(
            cheater_payout_key_bytes,
        ));
        let victim_payout_lock = crate::chain::SimulatedChain::wallet_lock_script(Privkey::from(
            victim_payout_key_bytes,
        ));

        let (ch, udt_script, total_udt_balance, pay_amount) = {
            use fnn::fiber::network::{AcceptChannelCommand, OpenChannelCommand};
            let (udt_script, funding_amt, pay_amt) = if use_udt {
                let script = fnn::ckb::contracts::get_script_by_contract(
                    fnn::ckb::contracts::Contract::SimpleUDT,
                    &[0x4bu8; 32],
                );
                (Some(script), 100_000u128, 10_000u128)
            } else {
                (None, FUNDING_AMOUNT, 100 * 100_000_000u128)
            };
            self.until("breach-reorg peers connected", |s| {
                Ok(s.runtime.link(cheater, victim).then_some(()))
            })?;
            let payee = self.runtime.peers[victim];
            let open_reply = self.runtime.request(cheater, |reply| {
                FiberActorCommand::OpenChannel(
                    OpenChannelCommand {
                        pubkey: payee,
                        funding_amount: funding_amt,
                        public: true,
                        one_way: false,
                        shutdown_script: Some(cheater_payout_lock.clone()),
                        funding_udt_type_script: udt_script.clone(),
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
            let temp_id = self
                .reply("breach-reorg open channel", open_reply)?
                .channel_id;
            self.until("breach-reorg channel acceptance pending", |s| {
                Ok(s.runtime.nodes.borrow()[victim]
                    .pending_channels
                    .contains(&temp_id)
                    .then_some(()))
            })?;
            let accept_reply = self.runtime.request(victim, |reply| {
                FiberActorCommand::AcceptChannel(
                    AcceptChannelCommand {
                        temp_channel_id: temp_id,
                        funding_amount: funding_amt,
                        shutdown_script: Some(victim_payout_lock.clone()),
                        max_tlc_value_in_flight: None,
                        max_tlc_number_in_flight: None,
                        min_tlc_value: None,
                        tlc_fee_proportional_millionths: Some(0),
                        tlc_expiry_delta: None,
                    },
                    reply,
                )
            })?;
            let channel = self
                .reply("breach-reorg accept channel", accept_reply)?
                .new_channel_id;
            self.wait_online(cheater, victim, &channel)?;
            let total_udt = if udt_script.is_some() {
                funding_amt * 2
            } else {
                0
            };
            (channel, udt_script, total_udt, pay_amt)
        };

        let funding = self
            .runtime
            .channel(cheater, &ch)
            .context("missing cheater channel state")?
            .get_funding_transaction_outpoint()
            .context("missing funding outpoint")?;

        let inspect_commitment = |tx: &ckb_types::core::TransactionView,
                                  expect_udt: bool|
         -> Result<(u64, u128, u128)> {
            let out0 = tx
                .output(0)
                .context("revoked commitment missing output 0")?;
            let cap = u128::from(Unpack::<u64>::unpack(&out0.capacity()));
            let args = out0.lock().args().raw_data();
            ensure!(
                args.len() >= 36,
                "unexpected commitment lock args length {}",
                args.len()
            );
            let commit_num =
                u64::from_be_bytes(args[28..36].try_into().expect("8-byte commitment number"));
            let udt_amt = if expect_udt {
                let data = tx
                    .outputs_data()
                    .get(0)
                    .context("UDT commitment missing output data 0")?
                    .raw_data();
                ensure!(
                    data.len() >= 16,
                    "UDT commitment output data too short: {}",
                    data.len()
                );
                u128::from_le_bytes(data[..16].try_into().expect("16-byte UDT amount"))
            } else {
                0
            };
            Ok((commit_num, cap, udt_amt))
        };

        let send_advance_payment =
            |driver: &mut Self, rng: &mut crate::prng::SimPrng, step_label: &str| -> Result<()> {
                let preimage = Hash256::from(rng.random::<[u8; 32]>());
                let payment_hash: Hash256 = HashAlgorithm::CkbHash.hash(preimage).into();
                let victim_key = Privkey::from([(victim + 1) as u8; 32]);
                let mut builder = InvoiceBuilder::new(Currency::Fibd)
                    .amount(Some(pay_amount))
                    .payment_hash(payment_hash)
                    .payee_pub_key(driver.runtime.peers[victim].into());
                if let Some(script) = udt_script.clone() {
                    builder = builder.udt_type_script(script);
                }
                let invoice = builder.build_with_sign(|msg| {
                    secp256k1::SECP256K1.sign_ecdsa_recoverable(msg, &victim_key.0)
                })?;
                let invoice_str = invoice.to_string();
                let mut add_reply = driver.runtime.request(victim, |reply| {
                    FiberActorCommand::AddInvoice(invoice, Some(preimage), reply)
                })?;
                let inv_label = format!("breach-reorg {step_label} invoice recorded");
                driver.until(&inv_label, |_| {
                    receive(&mut add_reply)?.transpose().map_err(Into::into)
                })?;

                let pay_reply = driver.runtime.request(cheater, |reply| {
                    FiberActorCommand::SendPaymentWithRouter(
                        SendPaymentWithRouterCommand {
                            invoice: Some(invoice_str),
                            router: vec![RouterHop {
                                target: driver.runtime.peers[victim],
                                channel_outpoint: funding.clone(),
                                amount_received: pay_amount,
                                incoming_tlc_expiry: DEFAULT_FINAL_TLC_EXPIRY_DELTA,
                            }],
                            ..Default::default()
                        },
                        reply,
                    )
                })?;
                let pay_label = format!("breach-reorg {step_label} payment");
                ensure!(driver.reply(&pay_label, pay_reply)?.payment_hash == payment_hash);
                let settle_label = format!("breach-reorg {step_label} payment settles");
                driver.until(&settle_label, |s| {
                    let ok = s.runtime.payment_status(cheater, payment_hash)
                        == Some(PaymentStatus::Success);
                    let idle = [cheater, victim].into_iter().all(|n| {
                        s.runtime
                            .channel(n, &ch)
                            .is_some_and(|st| !st.tlc_state.waiting_ack && !st.any_tlc_pending())
                    });
                    Ok((ok && idle).then_some(()))
                })?;
                driver.wait_payment_actor(cheater)?;
                Ok(())
            };

        // Snapshot Breach Tx #1 (initial commitment), then advance via Payment #1 to revoke it.
        let breach_tx_1 = self.runtime.snapshot_commitment_tx(cheater, &ch)?;
        let (breach_num_1, breach_1_cap, breach_1_udt) = inspect_commitment(&breach_tx_1, use_udt)?;
        send_advance_payment(self, &mut rng, "advance-1")?;

        // Snapshot Breach Tx #2 (post-Payment #1 commitment), then advance via Payment #2 to revoke it.
        let breach_tx_2 = self.runtime.snapshot_commitment_tx(cheater, &ch)?;
        let (breach_num_2, breach_2_cap, breach_2_udt) = inspect_commitment(&breach_tx_2, use_udt)?;
        ensure!(
            breach_tx_2.hash() != breach_tx_1.hash() && breach_num_2 > breach_num_1,
            "breach tx #2 must differ from breach tx #1 (num1={breach_num_1}, num2={breach_num_2})"
        );
        send_advance_payment(self, &mut rng, "advance-2")?;

        // Wait until victim's watchtower persists revocation data covering both revoked commitments.
        self.until(
            "victim watchtower persists revocation data covering both breach commitments",
            |s| {
                let towers = s
                    .runtime
                    .watchtowers
                    .as_ref()
                    .context("watchtower controls missing")?;
                let store = towers[victim_tower_idx].store.borrow();
                let has_revocation = store.as_ref().is_some_and(|store| {
                    store
                        .get_watch_channels_with_nodes()
                        .into_iter()
                        .find(|(owner, item)| *owner == victim_owner_id && item.channel_id == ch)
                        .and_then(|(_, item)| item.revocation_data)
                        .is_some_and(|rev| rev.commitment_number >= breach_num_2)
                });
                Ok(has_revocation.then_some(()))
            },
        )?;
        self.drain_external_watchtowers()?;

        let cheater_shutdown_lock = self
            .runtime
            .channel(cheater, &ch)
            .context("missing cheater channel state")?
            .get_local_shutdown_script();
        let victim_shutdown_lock = self
            .runtime
            .channel(victim, &ch)
            .context("missing victim channel state")?
            .get_local_shutdown_script();
        let fee_payer_key = if shared_tower {
            Privkey::from([0x57; 32])
        } else {
            Privkey::from([(victim + 1) as u8; 32])
        };
        let fee_payer_lock = crate::chain::SimulatedChain::wallet_lock_script(fee_payer_key);

        let cheater_ckb_before = self.runtime.chain.lock_capacity(&cheater_shutdown_lock);
        let victim_ckb_before = self.runtime.chain.lock_capacity(&victim_shutdown_lock);
        let fee_payer_ckb_before = self.runtime.chain.lock_capacity(&fee_payer_lock);
        let victim_udt_before = udt_script
            .as_ref()
            .map(|s| {
                self.runtime
                    .chain
                    .lock_udt_balance(&victim_shutdown_lock, s)
            })
            .unwrap_or(0);
        let cheater_udt_before = udt_script
            .as_ref()
            .map(|s| {
                self.runtime
                    .chain
                    .lock_udt_balance(&cheater_shutdown_lock, s)
            })
            .unwrap_or(0);

        // Step 2: Broadcast Breach Tx #1 -> confirmed on chain (block H).
        let breach_hash_1 = self.runtime.chain.submit_raw_transaction(breach_tx_1)?;
        ensure!(
            self.runtime.chain.confirmed_spend(&funding) == Some(breach_hash_1),
            "breach tx #1 {breach_hash_1} must spend funding {funding}"
        );
        self.advance_clock_by(10);

        // Step 3: Watchtower detects Breach Tx #1 and confirms Penalty Tx #1 (block H+1).
        self.scan_onchain([victim])?;
        let penalty_hash_1 = self.until(
            "watchtower confirms initial penalty sweep for breach tx #1",
            |s| {
                if s.runtime.elapsed().as_millis().is_multiple_of(25) {
                    s.scan_onchain([victim])?;
                }
                if !s.runtime.chain.commitment_settled(breach_hash_1) {
                    return Ok(None);
                }
                Ok(s.runtime.chain.commitment_spend(breach_hash_1))
            },
        )?;
        let penalty_1_tx = self
            .runtime
            .chain
            .confirmed_transaction(penalty_hash_1)
            .context("missing initial confirmed penalty sweep tx")?;
        let penalty_1_w0 = penalty_1_tx
            .witnesses()
            .get(0)
            .context("initial penalty sweep missing witness 0")?;
        ensure!(
            penalty_1_w0.raw_data().get(16) == Some(&0x00),
            "initial penalty sweep witness did not use revocation unlock_count=0x00"
        );
        let penalty_1_block = match self.runtime.chain.tx_status(penalty_hash_1) {
            Some(TxStatus::Committed(block_num, ..)) => block_num,
            other => anyhow::bail!(
                "expected initial penalty tx {penalty_hash_1} to be Committed, got {other:?}"
            ),
        };

        let variant_label = if swap_breach_variant {
            "2blk_swap_breach"
        } else {
            "1blk_drop_penalty"
        };
        let asset_label = if use_udt { "SimpleUDT" } else { "CKB" };
        self.runtime.note(format_args!(
            "breach-reorg probe ({asset_label}, {variant_label}, tower={tower_mode:?}, shared={shared_tower}) {}->{} ch={ch} breach1={breach_hash_1}#{breach_num_1} penalty1={penalty_hash_1}@blk{penalty_1_block}",
            NAMES[cheater], NAMES[victim]
        ));

        // Step 4: Trigger reorg (Variant A or Variant B) and verify Watchtower re-sweeps!
        let (canonical_breach_hash, canonical_breach_cap, canonical_breach_udt, final_penalty_hash) =
            if !swap_breach_variant {
                // Variant A (1-block reorg on penalty tx): roll back & evict block H+1's penalty tx,
                // mine a competing empty block, and verify Watchtower re-detects & re-sweeps breach #1.
                ensure!(
                    self.runtime.chain.reorg_and_evict_tx(penalty_hash_1),
                    "Variant A failed to reorg & evict initial penalty tx {penalty_hash_1}"
                );
                let breach_1_outpoint = OutPoint::new(breach_hash_1.into(), 0);
                ensure!(
                    self.runtime.chain.commitment_spend(breach_hash_1).is_none()
                        && self.runtime.chain.live_cell(&breach_1_outpoint).is_some(),
                    "breach tx #1 commitment output must be live again after Variant A 1-block reorg"
                );
                // Mine competing empty block(s) and exercise real watchtower mempool staging
                // (`Pending` -> `Proposed` across `PeriodicCheck` ticks) followed by mempool
                // eviction (`drop_reorged_tx` -> `TxStatus::Unknown`), proving
                // `reconcile_watchtower_held_cells` retains holds during `Pending`/`Proposed`,
                // releases them on `Unknown`, and cleanly re-sweeps on-chain.
                self.runtime.chain.arm_stage_next_watchtower_tx();
                self.advance_clock_by(20);
                for _ in 0..3 {
                    self.step()?;
                }
                let staged_hash = self.until(
                    "watchtower re-sweep staged in Pending mempool after Variant A reorg",
                    |s| {
                        if s.runtime.elapsed().as_millis().is_multiple_of(25) {
                            s.scan_onchain([victim])?;
                        }
                        Ok(s.runtime.chain.pending_tx_spending(&breach_1_outpoint))
                    },
                )?;
                ensure!(
                    matches!(
                        self.runtime.chain.tx_status(staged_hash),
                        Some(TxStatus::Pending)
                    ),
                    "expected staged watchtower re-sweep {staged_hash} to be Pending"
                );
                self.scan_onchain([victim])?;
                for _ in 0..3 {
                    self.step()?;
                }
                ensure!(
                    self.runtime.chain.propose_staged_tx(staged_hash),
                    "failed to promote staged watchtower re-sweep {staged_hash} to Proposed"
                );
                self.scan_onchain([victim])?;
                for _ in 0..3 {
                    self.step()?;
                }
                ensure!(
                    self.runtime.chain.drop_reorged_tx(staged_hash),
                    "failed to evict Proposed watchtower re-sweep {staged_hash} from mempool"
                );
                self.coverage.hit("watchtower_mempool_staging_evict_resweep");

                let resweep_hash = self.until(
                    "watchtower re-sweeps breach tx #1 after 1-block penalty reorg",
                    |s| {
                        if s.runtime.elapsed().as_millis().is_multiple_of(25) {
                            s.scan_onchain([victim])?;
                        }
                        if !s.runtime.chain.commitment_settled(breach_hash_1) {
                            return Ok(None);
                        }
                        Ok(s.runtime.chain.commitment_spend(breach_hash_1))
                    },
                )?;
                (breach_hash_1, breach_1_cap, breach_1_udt, resweep_hash)
            } else {
                // Variant B (2-block reorg swapping breach tx): roll back BOTH H+1 (penalty #1)
                // and H (breach #1), confirm competing revoked breach #2, and verify Watchtower
                // detects breach #2 and confirms a new penalty sweep for breach #2.
                ensure!(
                    self.runtime.chain.reorg_and_evict_tx(penalty_hash_1),
                    "Variant B failed to reorg & evict initial penalty tx {penalty_hash_1}"
                );
                ensure!(
                    self.runtime.chain.reorg_and_evict_tx(breach_hash_1),
                    "Variant B failed to reorg & evict initial breach tx {breach_hash_1}"
                );
                ensure!(
                    self.runtime.chain.confirmed_spend(&funding).is_none()
                        && self.runtime.chain.live_cell(&funding).is_some(),
                    "funding cell {funding} must be live again after Variant B 2-block reorg"
                );
                self.advance_clock_by(20);
                for _ in 0..3 {
                    self.step()?;
                }

                let breach_hash_2 = self.runtime.chain.submit_raw_transaction(breach_tx_2)?;
                ensure!(
                    self.runtime.chain.confirmed_spend(&funding) == Some(breach_hash_2),
                    "competing breach tx #2 {breach_hash_2} must spend funding {funding}"
                );
                ensure!(
                    self.runtime
                        .chain
                        .confirmed_transaction(breach_hash_1)
                        .is_none()
                        && self
                            .runtime
                            .chain
                            .confirmed_transaction(penalty_hash_1)
                            .is_none(),
                    "reorged breach #1 and penalty #1 must not remain confirmed on canonical chain"
                );
                self.advance_clock_by(10);

                let penalty_hash_2 = self.until(
                    "watchtower detects breach tx #2 and confirms new penalty sweep after 2-block reorg",
                    |s| {
                        if s.runtime.elapsed().as_millis().is_multiple_of(25) {
                            s.scan_onchain([victim])?;
                        }
                        if !s.runtime.chain.commitment_settled(breach_hash_2) {
                            return Ok(None);
                        }
                        Ok(s.runtime.chain.commitment_spend(breach_hash_2))
                    },
                )?;
                ensure!(
                    penalty_hash_2 != penalty_hash_1,
                    "Variant B penalty sweep for breach #2 must be a distinct transaction from penalty #1"
                );
                (breach_hash_2, breach_2_cap, breach_2_udt, penalty_hash_2)
            };

        // Step 5: Strict canonical chain, witness, CKB & SimpleUDT conservation, and state audits.
        let final_penalty_block = match self.runtime.chain.tx_status(final_penalty_hash) {
            Some(TxStatus::Committed(block_num, ..)) => block_num,
            other => anyhow::bail!(
                "expected final penalty tx {final_penalty_hash} to be Committed, got {other:?}"
            ),
        };
        ensure!(
            final_penalty_block > penalty_1_block,
            "final penalty tx {final_penalty_hash} must confirm on a strictly higher block after reorg (before={penalty_1_block}, after={final_penalty_block})"
        );
        ensure!(
            self.runtime.chain.confirmed_spend(&funding) == Some(canonical_breach_hash)
                && self.runtime.chain.commitment_spend(canonical_breach_hash)
                    == Some(final_penalty_hash)
                && self.runtime.chain.commitment_settled(canonical_breach_hash),
            "canonical chain must contain final penalty sweep {final_penalty_hash} spending {canonical_breach_hash}"
        );

        let final_penalty_tx = self
            .runtime
            .chain
            .confirmed_transaction(final_penalty_hash)
            .context("missing confirmed final penalty sweep transaction")?;
        let final_w0 = final_penalty_tx
            .witnesses()
            .get(0)
            .context("final penalty sweep missing witness 0")?;
        ensure!(
            final_w0.raw_data().get(16) == Some(&0x00),
            "final penalty sweep witness did not use revocation unlock_count=0x00"
        );
        let penalty_output = final_penalty_tx
            .output(0)
            .context("final penalty sweep missing output 0")?;
        ensure!(
            penalty_output.lock() == victim_shutdown_lock,
            "final penalty sweep output 0 did not pay to honest victim shutdown lock"
        );
        let penalty_ckb = u128::from(Unpack::<u64>::unpack(&penalty_output.capacity()));
        ensure!(
            penalty_ckb + 100_000_000 >= canonical_breach_cap,
            "final penalty sweep CKB output {penalty_ckb} too small for commitment capacity {canonical_breach_cap}"
        );

        let cheater_ckb_after = self.runtime.chain.lock_capacity(&cheater_shutdown_lock);
        let victim_ckb_after = self.runtime.chain.lock_capacity(&victim_shutdown_lock);
        let fee_payer_ckb_after = self.runtime.chain.lock_capacity(&fee_payer_lock);

        if cheater_shutdown_lock != victim_shutdown_lock {
            ensure!(
                cheater_ckb_after == cheater_ckb_before,
                "cheater CKB balance changed after revoked breach reorg: before={cheater_ckb_before} after={cheater_ckb_after}"
            );
        }
        if let Some(script) = udt_script.as_ref() {
            ensure!(
                penalty_output.type_().to_opt().as_ref() == Some(script),
                "SimpleUDT penalty sweep output 0 missing SimpleUDT type script"
            );
            let penalty_data = final_penalty_tx
                .outputs_data()
                .get(0)
                .context("SimpleUDT penalty sweep missing output data 0")?
                .raw_data();
            ensure!(
                penalty_data.len() >= 16,
                "SimpleUDT penalty sweep output data too short: {}",
                penalty_data.len()
            );
            let penalty_udt =
                u128::from_le_bytes(penalty_data[..16].try_into().expect("16-byte UDT amount"));
            ensure!(
                penalty_udt == total_udt_balance && penalty_udt == canonical_breach_udt,
                "SimpleUDT penalty sweep amount mismatch: output={penalty_udt} expected={total_udt_balance} breach={canonical_breach_udt}"
            );
            let victim_udt_after = self
                .runtime
                .chain
                .lock_udt_balance(&victim_shutdown_lock, script);
            let cheater_udt_after = self
                .runtime
                .chain
                .lock_udt_balance(&cheater_shutdown_lock, script);
            ensure!(
                victim_udt_after == victim_udt_before + total_udt_balance,
                "SimpleUDT conservation violation on victim lock: before={victim_udt_before} after={victim_udt_after} expected_delta={total_udt_balance}"
            );
            ensure!(
                cheater_udt_after == cheater_udt_before,
                "cheater gained SimpleUDT from revoked breach: before={cheater_udt_before} after={cheater_udt_after}"
            );
            ensure!(
                fee_payer_ckb_after < fee_payer_ckb_before,
                "watchtower fee wallet did not pay fee for SimpleUDT penalty resweep: before={fee_payer_ckb_before} after={fee_payer_ckb_after}"
            );
        } else {
            ensure!(
                penalty_output.type_().is_none(),
                "CKB penalty sweep output 0 unexpectedly carried a type script"
            );
            if victim_shutdown_lock != fee_payer_lock {
                ensure!(
                    victim_ckb_after == victim_ckb_before + penalty_ckb,
                    "CKB conservation violation on victim shutdown lock: before={victim_ckb_before} after={victim_ckb_after} expected_delta={penalty_ckb}"
                );
                ensure!(
                    fee_payer_ckb_after < fee_payer_ckb_before,
                    "watchtower fee wallet did not pay fee for CKB penalty resweep: before={fee_payer_ckb_before} after={fee_payer_ckb_after}"
                );
            } else {
                ensure!(
                    victim_ckb_after + 100_000_000 >= victim_ckb_before + penalty_ckb
                        && victim_ckb_after < victim_ckb_before + penalty_ckb,
                    "CKB conservation violation on combined victim/fee lock: before={victim_ckb_before} after={victim_ckb_after} penalty={penalty_ckb}"
                );
            }
        }

        // Verify both endpoints settle cleanly with zero leaked TLCs and no stuck watchtower state.
        self.scan_onchain([cheater, victim])?;
        self.until(
            "victim and cheater converge after revoked breach reorg penalty resweep",
            |s| {
                if s.runtime.elapsed().as_millis().is_multiple_of(50) {
                    s.scan_onchain([cheater, victim])?;
                }
                let converged = [cheater, victim].into_iter().all(|node| {
                    s.runtime.channel(node, &ch).is_some_and(|st| {
                        matches!(st.state, ChannelState::Closed(_))
                            && !st.is_waiting_onchain_settlement()
                            && st.tlc_state.all_tlcs().next().is_none()
                    })
                });
                Ok(converged.then_some(()))
            },
        )?;

        self.coverage.hit("swarm_revoked_breach_reorg_resweep");
        self.runtime.note(format_args!(
            "breach-reorg probe PASSED ({asset_label}, {variant_label}, tower={tower_mode:?}, shared={shared_tower}): {} swept {canonical_breach_hash} via {final_penalty_hash}@blk{final_penalty_block} ckb={penalty_ckb} udt={total_udt_balance}",
            NAMES[victim]
        ));
        Ok(())
    }
}
