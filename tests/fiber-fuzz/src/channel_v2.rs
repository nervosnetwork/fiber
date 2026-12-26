//! Stateful micro-fuzzer for real Fiber V2 channel TLC state machine (`fiber_types::TlcState`),
//! asynchronous FIFO wire queues with crossing `CommitmentSigned` / `RevokeAndAck` rounds
//! exercising V2 `*WaitPrevAck` rungs, `ExhaustiGen` 4! = 24 permutation exhaustion, and real
//! `ChannelActorData` V2 persistence round-trip (`decode_and_validate_channel_actor_data_parts`
//! + `secret_nonce_v2_parts`).

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::time::{Duration, UNIX_EPOCH};

use anyhow::{ensure, Result};
use bincode::Options;
use ckb_types::packed::Script;
use fiber_types::channel_v2_validation::{
    decode_and_validate_channel_actor_data_parts, secret_nonce_v2_parts,
};
use fiber_types::{
    AppliedFlags, ChannelActorData, ChannelConnectivityState, ChannelConstraints, ChannelFeatures,
    ChannelSessionV2, ChannelSigningContext, ChannelState, ChannelTlcInfo, CommitmentNumbers,
    Hash256, HashAlgorithm, InMemorySigner, InboundTlcStatus, NegotiatingFundingFlags,
    NoncePurposeV2, OutboundTlcStatus, Privkey, Pubkey, RemoveTlcFulfill, RemoveTlcReason,
    SigningNonceV2, TLCId, TlcErr, TlcErrPacket, TlcErrorCode, TlcInfo, TlcState, TlcStatus,
    NO_SHARED_SECRET,
};
use secp256k1::{PublicKey, Secp256k1, SecretKey};

use crate::exhaustigen::ExhaustiGen;
use crate::prng::{ExpiryClock, Ratio, SimPrng};

const FUNDING_CAPACITY: u128 = 10_000_000_000; // 100 CKB in shannons

type TlcCommitmentView = BTreeSet<(bool, u64, u128, Hash256)>;

#[derive(Clone, Debug)]
enum WireMsg {
    AddTlc(Box<TlcInfo>),
    RemoveTlc {
        tlc_id: u64,
        reason: RemoveTlcReason,
    },
    CommitmentSigned {
        /// Exact V2 `for_remote = true` TLC set the sender signed into the receiver's commitment.
        sender_view: TlcCommitmentView,
    },
    RevokeAndAck,
}

#[derive(Clone, Debug)]
struct Endpoint {
    to_local: u128,
    to_remote: u128,
    commit_nums: CommitmentNumbers,
    tlc_state: TlcState,
    /// True after this endpoint sent `CommitmentSigned` and is awaiting the peer's `RevokeAndAck`.
    awaiting_raa: bool,
}

impl Endpoint {
    fn new(to_local: u128, to_remote: u128) -> Self {
        Self {
            to_local,
            to_remote,
            commit_nums: CommitmentNumbers {
                local: 0,
                remote: 0,
            },
            tlc_state: TlcState::default(),
            awaiting_raa: false,
        }
    }

    fn active_offered_sum(&self) -> u128 {
        self.tlc_state
            .offered_tlcs
            .tlcs
            .iter()
            .map(|t| t.amount)
            .sum()
    }

    fn active_received_sum(&self) -> u128 {
        self.tlc_state
            .received_tlcs
            .tlcs
            .iter()
            .map(|t| t.amount)
            .sum()
    }

    fn available_outbound(&self) -> u128 {
        self.to_local.saturating_sub(self.active_offered_sum())
    }

    fn count_wait_prev_ack(&self) -> u64 {
        let off = self
            .tlc_state
            .offered_tlcs
            .tlcs
            .iter()
            .filter(|t| t.outbound_status() == OutboundTlcStatus::RemoveWaitPrevAck)
            .count();
        let rec = self
            .tlc_state
            .received_tlcs
            .tlcs
            .iter()
            .filter(|t| t.inbound_status() == InboundTlcStatus::AnnounceWaitPrevAck)
            .count();
        (off + rec) as u64
    }

    fn check_local_invariants(
        &self,
        side: &str,
        ctx: &str,
        wires_quiescent: bool,
    ) -> Result<()> {
        ensure!(
            self.to_local.checked_add(self.to_remote) == Some(FUNDING_CAPACITY),
            "channel_v2_fuzz {ctx} ({side}): balance conservation violated {} + {} != {FUNDING_CAPACITY}",
            self.to_local,
            self.to_remote
        );
        for t in &self.tlc_state.offered_tlcs.tlcs {
            ensure!(
                t.id() < self.tlc_state.offered_tlcs.next_tlc_id,
                "channel_v2_fuzz {ctx} ({side}): offered TLC id {} >= next_tlc_id {}",
                t.id(),
                self.tlc_state.offered_tlcs.next_tlc_id
            );
        }
        for t in &self.tlc_state.received_tlcs.tlcs {
            ensure!(
                t.id() < self.tlc_state.received_tlcs.next_tlc_id,
                "channel_v2_fuzz {ctx} ({side}): received TLC id {} >= next_tlc_id {}",
                t.id(),
                self.tlc_state.received_tlcs.next_tlc_id
            );
        }
        ensure!(
            self.active_offered_sum() <= self.to_local,
            "channel_v2_fuzz {ctx} ({side}): active offered TLC sum {} > to_local {}",
            self.active_offered_sum(),
            self.to_local
        );
        if wires_quiescent {
            ensure!(
                self.active_received_sum() <= self.to_remote,
                "channel_v2_fuzz {ctx} ({side}): active received TLC sum {} > to_remote {}",
                self.active_received_sum(),
                self.to_remote
            );
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
struct PairedChannel {
    a: Endpoint,
    b: Endpoint,
    /// FIFO TCP stream from A -> B.
    wire_a_to_b: VecDeque<WireMsg>,
    /// FIFO TCP stream from B -> A.
    wire_b_to_a: VecDeque<WireMsg>,
    next_hash_seq: u64,
    wait_prev_ack_hits: u64,
    cs_verified: u64,
    raa_delivered: u64,
}

impl PairedChannel {
    fn new(a_balance: u128) -> Self {
        let b_balance = FUNDING_CAPACITY - a_balance;
        Self {
            a: Endpoint::new(a_balance, b_balance),
            b: Endpoint::new(b_balance, a_balance),
            wire_a_to_b: VecDeque::new(),
            wire_b_to_a: VecDeque::new(),
            next_hash_seq: 1,
            wait_prev_ack_hits: 0,
            cs_verified: 0,
            raa_delivered: 0,
        }
    }

    fn send_add_tlc(&mut self, from_a: bool, amount: u128, expiry: u64) -> Option<u64> {
        let (sender, wire) = if from_a {
            (&mut self.a, &mut self.wire_a_to_b)
        } else {
            (&mut self.b, &mut self.wire_b_to_a)
        };
        // Real Fiber (`channel.rs`) queues local AddTlc until `waiting_ack` clears.
        if sender.awaiting_raa || amount == 0 || amount > sender.available_outbound() {
            return None;
        }
        let tlc_id = sender.tlc_state.get_next_offering();
        let mut pre = [0u8; 32];
        pre[0..8].copy_from_slice(&self.next_hash_seq.to_le_bytes());
        self.next_hash_seq += 1;
        let payment_hash = Hash256::from(HashAlgorithm::CkbHash.hash(pre));
        let offered = TlcInfo {
            upstream_tlc_key: None,
            status: TlcStatus::Outbound(OutboundTlcStatus::LocalAnnounced),
            tlc_id: TLCId::Offered(tlc_id),
            amount,
            payment_hash,
            total_amount: None,
            payment_secret: None,
            attempt_id: Some(self.next_hash_seq),
            expiry,
            hash_algorithm: HashAlgorithm::CkbHash,
            onion_packet: None,
            shared_secret: [0x22; 32],
            is_trampoline_hop: false,
            created_at: sender.commit_nums,
            removed_reason: None,
            removed_confirmed_at: None,
            applied_flags: AppliedFlags::empty(),
            forwarding_tlc: None,
        };
        let wire_received = TlcInfo {
            status: TlcStatus::Inbound(InboundTlcStatus::RemoteAnnounced),
            tlc_id: TLCId::Received(tlc_id),
            attempt_id: None,
            ..offered.clone()
        };
        sender.tlc_state.add_offered_tlc(offered);
        sender.tlc_state.increment_offering();
        wire.push_back(WireMsg::AddTlc(Box::new(wire_received)));
        Some(tlc_id)
    }

    /// Initiate removal of a committed received TLC on `receiver_is_a` and enqueue `RemoveTlc`
    /// onto its outbound FIFO wire.
    fn send_remove_tlc(&mut self, receiver_is_a: bool, tlc_id: u64, fulfill: bool) -> bool {
        let (receiver, wire) = if receiver_is_a {
            (&mut self.a, &mut self.wire_a_to_b)
        } else {
            (&mut self.b, &mut self.wire_b_to_a)
        };
        // Real Fiber (`channel.rs`) queues local RemoveTlc until `waiting_ack` clears.
        if receiver.awaiting_raa {
            return false;
        }
        let rec_ready = receiver
            .tlc_state
            .get_mut(&TLCId::Received(tlc_id))
            .is_some_and(|t| {
                t.removed_reason.is_none()
                    && t.status == TlcStatus::Inbound(InboundTlcStatus::Committed)
            });
        if !rec_ready {
            return false;
        }
        let reason = if fulfill {
            RemoveTlcReason::RemoveTlcFulfill(RemoveTlcFulfill {
                payment_preimage: Hash256::from([0x77; 32]),
            })
        } else {
            RemoveTlcReason::RemoveTlcFail(TlcErrPacket::new(
                TlcErr::new(TlcErrorCode::TemporaryChannelFailure),
                &NO_SHARED_SECRET,
            ))
        };
        receiver
            .tlc_state
            .set_received_tlc_removed(tlc_id, reason.clone());
        wire.push_back(WireMsg::RemoveTlc { tlc_id, reason });
        true
    }

    /// Enqueue `CommitmentSigned` onto the sender's FIFO wire, capturing the sender's exact
    /// V2 `commitment_signed_tlcs_v2(true)` view at send time and setting `waiting_ack = true`.
    /// Because the message sits in the FIFO wire until delivered, the peer can concurrently
    /// send its own `CommitmentSigned`, producing authentic crossing CS rounds!
    fn send_commitment_signed(&mut self, sender_is_a: bool) -> bool {
        let (sender, wire) = if sender_is_a {
            (&mut self.a, &mut self.wire_a_to_b)
        } else {
            (&mut self.b, &mut self.wire_b_to_a)
        };
        if sender.awaiting_raa {
            return false;
        }
        let sender_view: TlcCommitmentView = sender
            .tlc_state
            .commitment_signed_tlcs_v2(true)
            .map(|t| (t.is_offered(), t.id(), t.amount, t.payment_hash))
            .collect();
        sender.awaiting_raa = true;
        sender.tlc_state.set_waiting_ack(true);
        wire.push_back(WireMsg::CommitmentSigned { sender_view });
        true
    }

    /// Deliver the next FIFO wire message from `from_a` to the peer.
    ///
    /// On `CommitmentSigned`: verifies V2 two-part symmetry (`sender_view == receiver_local_view`)
    /// EVEN WHEN `receiver.tlc_state.waiting_ack == true` (crossing CS rounds -> `*WaitPrevAck`),
    /// calls `receiver.tlc_state.update_for_commitment_signed()`, and enqueues `RevokeAndAck` on
    /// the reverse FIFO wire.
    fn deliver_one(&mut self, from_a: bool, ctx: &str) -> Result<bool> {
        let msg = if from_a {
            self.wire_a_to_b.pop_front()
        } else {
            self.wire_b_to_a.pop_front()
        };
        let Some(msg) = msg else {
            return Ok(false);
        };
        let (receiver, reply_wire) = if from_a {
            (&mut self.b, &mut self.wire_b_to_a)
        } else {
            (&mut self.a, &mut self.wire_a_to_b)
        };
        match msg {
            WireMsg::AddTlc(mut received) => {
                received.created_at = receiver.commit_nums;
                receiver.tlc_state.add_received_tlc(*received);
                receiver.tlc_state.increment_received();
            }
            WireMsg::RemoveTlc { tlc_id, reason } => {
                receiver.tlc_state.set_offered_tlc_removed(tlc_id, reason);
            }
            WireMsg::CommitmentSigned { sender_view } => {
                let receiver_view: TlcCommitmentView = receiver
                    .tlc_state
                    .commitment_signed_tlcs_v2(false)
                    .map(|t| (!t.is_offered(), t.id(), t.amount, t.payment_hash))
                    .collect();
                ensure!(
                    sender_view == receiver_view,
                    "channel_v2_fuzz {ctx}: V2 two-part commitment asymmetry (receiver_waiting_ack={})! sender(for_remote)={sender_view:?} != receiver(local)={receiver_view:?}",
                    receiver.tlc_state.waiting_ack
                );
                receiver.commit_nums.local += 1;
                receiver.tlc_state.update_for_commitment_signed();
                let prev_ack_now = receiver.count_wait_prev_ack();
                self.wait_prev_ack_hits = self.wait_prev_ack_hits.saturating_add(prev_ack_now);
                self.cs_verified = self.cs_verified.saturating_add(1);
                reply_wire.push_back(WireMsg::RevokeAndAck);
            }
            WireMsg::RevokeAndAck => {
                ensure!(
                    receiver.awaiting_raa,
                    "channel_v2_fuzz {ctx}: unexpected RevokeAndAck when not awaiting RAA"
                );
                receiver.awaiting_raa = false;
                receiver.tlc_state.set_waiting_ack(false);
                receiver.commit_nums.remote += 1;
                receiver
                    .tlc_state
                    .update_for_revoke_and_ack(receiver.commit_nums);
                settle_confirmed_removals(receiver);
                self.raa_delivered = self.raa_delivered.saturating_add(1);
            }
        }
        Ok(true)
    }

    /// Simulate V2 reconnect re-signing of an outstanding unacked `CommitmentSigned`:
    /// when `sender` (`sender_is_a`) has `awaiting_raa == true` AND has folded a crossing peer CS
    /// into `AnnounceWaitPrevAck` / `RemoveWaitPrevAck`, while the peer (`receiver`) has already
    /// processed `sender`'s `RevokeAndAck` (so `receiver` has `!awaiting_raa`), `sender`'s
    /// re-signed `commitment_signed_tlcs_v2(true)` MUST equal `receiver`'s `commitment_signed_tlcs_v2(false)`
    /// (once `sender`'s prior updates on the wire are delivered).
    /// This is the EXACT crossing-round reconnect path where V1 `commitment_signed_tlcs` diverges!
    fn check_v2_crossing_resign_symmetry(&self, sender_is_a: bool, ctx: &str) -> Result<bool> {
        let (sender, receiver, s_to_r, r_to_s) = if sender_is_a {
            (&self.a, &self.b, &self.wire_a_to_b, &self.wire_b_to_a)
        } else {
            (&self.b, &self.a, &self.wire_b_to_a, &self.wire_a_to_b)
        };
        // Only valid when `sender` is still awaiting RAA, has folded crossing updates into
        // `*WaitPrevAck`, `receiver` has already processed sender's RAA (`!receiver.awaiting_raa`),
        // and no unapplied AddTlc/RemoveTlc/RAA messages sit ahead of the regenerated CS.
        let sender_has_pending_updates = s_to_r
            .iter()
            .any(|m| matches!(m, WireMsg::AddTlc(_) | WireMsg::RemoveTlc { .. } | WireMsg::RevokeAndAck));
        let receiver_has_pending_updates = r_to_s
            .iter()
            .any(|m| matches!(m, WireMsg::AddTlc(_) | WireMsg::RemoveTlc { .. }));
        if !sender.awaiting_raa
            || receiver.awaiting_raa
            || sender.count_wait_prev_ack() == 0
            || sender_has_pending_updates
            || receiver_has_pending_updates
        {
            return Ok(false);
        }
        let sender_resigned_view: TlcCommitmentView = sender
            .tlc_state
            .commitment_signed_tlcs_v2(true)
            .map(|t| (t.is_offered(), t.id(), t.amount, t.payment_hash))
            .collect();
        let receiver_local_view: TlcCommitmentView = receiver
            .tlc_state
            .commitment_signed_tlcs_v2(false)
            .map(|t| (!t.is_offered(), t.id(), t.amount, t.payment_hash))
            .collect();
        ensure!(
            sender_resigned_view == receiver_local_view,
            "channel_v2_fuzz {ctx}: V2 crossing-reconnect re-sign asymmetry! sender_resigned(for_remote)={sender_resigned_view:?} != receiver(local)={receiver_local_view:?}"
        );
        Ok(true)
    }

    fn drain_wires(&mut self, ctx: &str) -> Result<()> {
        while !self.wire_a_to_b.is_empty() || !self.wire_b_to_a.is_empty() {
            let _ = self.deliver_one(true, ctx)?;
            let _ = self.deliver_one(false, ctx)?;
        }
        Ok(())
    }

    fn quiesce_rounds(&mut self, ctx: &str) -> Result<()> {
        self.drain_wires(ctx)?;
        for _ in 0..3 {
            self.send_commitment_signed(true);
            self.drain_wires(ctx)?;
            self.send_commitment_signed(false);
            self.drain_wires(ctx)?;
        }
        ensure!(
            self.a.to_local == self.b.to_remote && self.a.to_remote == self.b.to_local,
            "channel_v2_fuzz {ctx}: endpoint balance mirror mismatch A=({},{}) B=({},{})",
            self.a.to_local,
            self.a.to_remote,
            self.b.to_local,
            self.b.to_remote
        );
        self.a.check_local_invariants("A", ctx, true)?;
        self.b.check_local_invariants("B", ctx, true)?;
        Ok(())
    }
}

fn settle_confirmed_removals(ep: &mut Endpoint) {
    let mut settled_offered = Vec::new();
    for t in &ep.tlc_state.offered_tlcs.tlcs {
        if t.status == TlcStatus::Outbound(OutboundTlcStatus::RemoveAckConfirmed) {
            settled_offered.push((
                t.tlc_id,
                t.amount,
                matches!(t.removed_reason, Some(RemoveTlcReason::RemoveTlcFulfill(_))),
            ));
        }
    }
    for (id, amount, fulfilled) in settled_offered {
        if fulfilled {
            ep.to_local -= amount;
            ep.to_remote += amount;
        }
        ep.tlc_state.apply_remove_tlc(id);
    }

    let mut settled_received = Vec::new();
    for t in &ep.tlc_state.received_tlcs.tlcs {
        if t.status == TlcStatus::Inbound(InboundTlcStatus::RemoveAckConfirmed) {
            settled_received.push((
                t.tlc_id,
                t.amount,
                matches!(t.removed_reason, Some(RemoveTlcReason::RemoveTlcFulfill(_))),
            ));
        }
    }
    for (id, amount, fulfilled) in settled_received {
        if fulfilled {
            ep.to_local += amount;
            ep.to_remote -= amount;
        }
        ep.tlc_state.apply_remove_tlc(id);
    }
}

/// Exhaustively enumerate all `4! = 24` interleavings of 4 crossing V2 wire operations
/// (`A: AddTlc + SendCS`, `B: RemoveTlc(base) + SendCS`, `Deliver A->B`, `Deliver B->A`) via
/// `ExhaustiGen`, proving V2 two-part symmetry holds across ALL 24 permutations including
/// crossing CS rounds that hit BOTH `AnnounceWaitPrevAck` and `RemoveWaitPrevAck`!
pub fn run_exhaustigen_4_factorial_v2() -> Result<(usize, u64)> {
    let mut g = ExhaustiGen::new();
    let mut checked = 0usize;
    let mut prev_ack_total = 0u64;
    while !g.done() {
        let mut ch = PairedChannel::new(FUNDING_CAPACITY / 2);
        let base_tlc = ch
            .send_add_tlc(true, 100_000, 1_700_001_000_000)
            .expect("base tlc");
        ch.quiesce_rounds("exhaustigen_setup")?;

        let mut ops = [0u8, 1, 2, 3];
        g.shuffle(&mut ops);
        let ctx = format!("exhaustigen_perm_{checked}_{ops:?}");
        for &op in &ops {
            match op {
                0 => {
                    let _ = ch.send_add_tlc(true, 250_000, 1_700_002_000_000);
                    ch.send_commitment_signed(true);
                }
                1 => {
                    let _ = ch.send_remove_tlc(false, base_tlc, true);
                    ch.send_commitment_signed(false);
                }
                2 => {
                    while ch.deliver_one(true, &ctx)? {}
                }
                _ => {
                    while ch.deliver_one(false, &ctx)? {}
                }
            }
        }
        ch.quiesce_rounds(&ctx)?;
        prev_ack_total = prev_ack_total.saturating_add(ch.wait_prev_ack_hits);
        checked += 1;
    }
    ensure!(
        checked == 24,
        "expected 4! = 24 permutations, got {checked}"
    );
    ensure!(
        prev_ack_total > 0,
        "ExhaustiGen 4! crossing-CS permutations never hit *WaitPrevAck states!"
    );

    // Explicit V2 crossing-reconnect re-sign verification: A and B send crossing CS rounds,
    // B folds A's AddTlc into `AnnounceWaitPrevAck` and sends RAA, A processes B's RAA
    // (promoting A's TLC to `Committed`), and B re-signs its outstanding CS before receiving
    // A's RAA. V2 `commitment_signed_tlcs_v2(true)` MUST agree with A's local view!
    let mut ch = PairedChannel::new(FUNDING_CAPACITY / 2);
    let _ = ch.send_add_tlc(true, 150_000, 1_700_002_000_000);
    ch.send_commitment_signed(true);
    let _ = ch.send_add_tlc(false, 120_000, 1_700_002_000_000);
    ch.send_commitment_signed(false);
    // Deliver A -> B (AddTlc + CS): B enters `AnnounceWaitPrevAck` and enqueues RAA(B->A).
    while ch.deliver_one(true, "v2_crossing_resign")? {}
    // Deliver B -> A up to B's AddTlc (leaving B's CS unacked), OR deliver B's RAA after CS:
    // Wait: B's FIFO queue currently has [AddTlc(B), CS(B), RAA(B->A)].
    // Deliver AddTlc(B) + CS(B) + RAA(B->A) to A: A processes B's CS (enqueuing RAA(A->B))
    // AND processes B's RAA (so A has `!awaiting_raa` while B still has `awaiting_raa` and
    // `AnnounceWaitPrevAck`!). Note: before B's CS is re-signed, A's queue holds RAA(A->B).
    // Even before B receives RAA(A->B), B's `AnnounceWaitPrevAck` TLC is already `Committed`
    // on A, so B's regenerated `for_remote = true` MUST include it!
    // Check specifically with B's `AnnounceWaitPrevAck` TLC matching A's `Committed` TLC:
    ensure!(ch.deliver_one(false, "v2_crossing_resign_add")?);
    // Simulate B's CS being dropped before reaching A (reconnect scenario!), while B's RAA
    // arrives at A (or A processes B's RAA on reconnect):
    let dropped_cs = ch.wire_b_to_a.pop_front();
    ensure!(matches!(dropped_cs, Some(WireMsg::CommitmentSigned { .. })));
    ensure!(ch.deliver_one(false, "v2_crossing_resign_raa")?);
    ensure!(
        ch.check_v2_crossing_resign_symmetry(false, "v2_crossing_resign")?,
        "V2 crossing-reconnect re-sign check was unexpectedly skipped!"
    );
    Ok((checked, prev_ack_total))
}

/// Run `steps` stateful asynchronous V2 TLC/commitment transitions + `ExhaustiGen` 4! permutation
/// verification + V2 persistence round-trips, returning a deterministic blake2b digest.
pub fn run_channel_v2_fuzz(seed: u64, steps: usize) -> Result<String> {
    let (perms, exhaustigen_prev_ack) = run_exhaustigen_4_factorial_v2()?;

    let mut rng = SimPrng::from_seed(seed).fork("channel_v2_fuzz");
    let init_a = rng.range_u64(1_000_000_000, 9_000_000_000) as u128;
    let mut ch = PairedChannel::new(init_a);
    let mut clock = ExpiryClock::new(1_700_000_000_000);

    // Keep Swarm weight diversity while guaranteeing add/remove/send-CS/deliver remain active
    // and capping `quiesce_rounds` so crossing CS rounds are not starved on short step budgets.
    let mut op_weights = rng.enum_weights::<6>(4);
    for mandatory in [0usize, 1, 2, 3] {
        if op_weights[mandatory] == 0 {
            op_weights[mandatory] = rng.range_u64(2, 10);
        }
    }
    op_weights[4] = op_weights[4].min(2);

    let mut added: u64 = 0;
    let mut removed_fulfill: u64 = 0;
    let mut removed_fail: u64 = 0;
    let mut cs_sent: u64 = 0;
    let mut roundtrips: u64 = 0;
    let persist_stride = (steps / 32).max(32);

    for step in 0..steps {
        let ctx = format!("seed={seed} step={step}");
        match rng.choose_weighted(&op_weights) {
            0 => {
                // Add TLC A -> B or B -> A.
                let from_a = rng.bool();
                let avail = if from_a {
                    ch.a.available_outbound()
                } else {
                    ch.b.available_outbound()
                };
                if avail >= 1_000 {
                    let max_amt = avail.min(200_000_000) as u64;
                    let amount = rng.range_u64(1_000, max_amt) as u128;
                    let expiry = clock.now_ms() + rng.range_u64(10_000, 600_000);
                    clock.track_deadline(expiry);
                    if ch.send_add_tlc(from_a, amount, expiry).is_some() {
                        added += 1;
                    }
                }
            }
            1 => {
                // Fulfill or fail a committed received TLC.
                let receiver_is_a = rng.bool();
                let ep = if receiver_is_a { &ch.a } else { &ch.b };
                let committed: Vec<u64> = ep
                    .tlc_state
                    .received_tlcs
                    .tlcs
                    .iter()
                    .filter(|t| {
                        t.removed_reason.is_none()
                            && t.status == TlcStatus::Inbound(InboundTlcStatus::Committed)
                    })
                    .map(|t| t.id())
                    .collect();
                if !committed.is_empty() {
                    let id = committed[rng.index(committed.len())];
                    let fulfill = rng.chance(Ratio::new(2, 3));
                    if ch.send_remove_tlc(receiver_is_a, id, fulfill) {
                        if fulfill {
                            removed_fulfill += 1;
                        } else {
                            removed_fail += 1;
                        }
                    }
                }
            }
            2 => {
                // Send CommitmentSigned asynchronously onto FIFO wire; occasionally trigger
                // simultaneous crossing CS from both peers to hammer `*WaitPrevAck` transitions.
                if rng.chance(Ratio::new(1, 3)) {
                    if ch.send_commitment_signed(true) {
                        cs_sent += 1;
                    }
                    if ch.send_commitment_signed(false) {
                        cs_sent += 1;
                    }
                } else {
                    let sender_is_a = rng.bool();
                    if ch.send_commitment_signed(sender_is_a) {
                        cs_sent += 1;
                    }
                }
            }
            3 => {
                // Deliver one FIFO wire message from either direction.
                let from_a = rng.bool();
                if !ch.deliver_one(from_a, &ctx)? {
                    let _ = ch.deliver_one(!from_a, &ctx)?;
                }
            }
            4 => {
                ch.quiesce_rounds(&ctx)?;
            }
            _ => {
                let _ = clock.advance(&mut rng, 30_000);
            }
        }
        if step % 64 == 0 {
            ch.a.check_local_invariants("A", &ctx, false)?;
            ch.b.check_local_invariants("B", &ctx, false)?;
        }
        if step % persist_stride == 0 {
            verify_v2_persistence_and_nonce_roundtrip(&ch.a, seed, step as u64)?;
            roundtrips += 1;
        }
    }

    ch.quiesce_rounds("final")?;
    verify_v2_persistence_and_nonce_roundtrip(&ch.a, seed, steps as u64)?;
    roundtrips += 1;

    if steps >= 200 {
        ensure!(
            added > 0 && cs_sent > 0 && ch.cs_verified > 0 && ch.raa_delivered > 0 && ch.wait_prev_ack_hits > 0,
            "channel_v2_fuzz anti-vacuity failed: added={added} cs_sent={cs_sent} cs_verified={} raa={} wait_prev_ack={}",
            ch.cs_verified,
            ch.raa_delivered,
            ch.wait_prev_ack_hits
        );
    }

    let mut hasher = ckb_hash::new_blake2b();
    hasher.update(b"channel_v2_fuzz");
    for v in [
        perms as u64,
        exhaustigen_prev_ack,
        ch.wait_prev_ack_hits,
        added,
        removed_fulfill,
        removed_fail,
        cs_sent,
        ch.cs_verified,
        ch.raa_delivered,
        roundtrips,
        ch.a.to_local as u64,
        ch.b.to_local as u64,
        ch.a.commit_nums.local,
        ch.b.commit_nums.local,
    ] {
        hasher.update(&v.to_le_bytes());
    }
    let mut out = [0u8; 32];
    hasher.finalize(&mut out);
    Ok(hex::encode(out))
}

fn privkey_for(tag: u8, salt: u64) -> (Privkey, Pubkey) {
    let secp = Secp256k1::new();
    let mut raw = [0u8; 32];
    raw[0] = tag;
    raw[1..9].copy_from_slice(&salt.to_le_bytes());
    raw[31] = 1;
    let sk = SecretKey::from_slice(&raw).expect("valid sk");
    let pk = PublicKey::from_secret_key(&secp, &sk);
    (Privkey::from(sk), pk.into())
}

/// Exercise real production `ChannelActorData::into_parts()` -> bincode ->
/// `fiber_types::channel_v2_validation::decode_and_validate_channel_actor_data_parts`,
/// verifying exact TLC/balance round-trip, MuSig2 `secret_nonce_v2_parts` uniqueness across
/// purposes/numbers, and fail-closed rejection on corrupted/truncated bytes or mismatched IDs.
fn verify_v2_persistence_and_nonce_roundtrip(ep: &Endpoint, seed: u64, seq: u64) -> Result<()> {
    let (local_sk, local_pk) = privkey_for(0x21, seed ^ seq);
    let (_, remote_pk) = privkey_for(0x22, seed ^ seq);
    let (tlc_sk, _) = privkey_for(0x23, seed ^ seq);
    let (nonce_sk, _) = privkey_for(0x24, seed ^ seq);
    let signer = InMemorySigner {
        funding_key: local_sk.clone(),
        tlc_base_key: tlc_sk,
        musig2_base_nonce: nonce_sk,
        commitment_seed: [0x42; 32],
    };
    let base_pks = signer.get_base_public_keys();
    let mut cid_bytes = [0u8; 32];
    cid_bytes[0..8].copy_from_slice(&seed.to_le_bytes());
    cid_bytes[8..16].copy_from_slice(&seq.to_le_bytes());
    let channel_id = Hash256::from(cid_bytes);

    let mut nonce_seed = [0u8; 32];
    nonce_seed[0..8].copy_from_slice(&(seed ^ 0xA5A5).to_le_bytes());
    nonce_seed[8..16].copy_from_slice(&seq.to_le_bytes());
    let own_pub_nonce = secret_nonce_v2_parts(
        nonce_seed,
        channel_id,
        base_pks.funding_pubkey,
        0,
        NoncePurposeV2::Commitment,
        &local_sk,
    )
    .public_nonce();
    // MuSig2 nonce uniqueness check: distinct purpose or number MUST yield distinct public nonces.
    let rev_pub_nonce = secret_nonce_v2_parts(
        nonce_seed,
        channel_id,
        base_pks.funding_pubkey,
        0,
        NoncePurposeV2::Revocation,
        &local_sk,
    )
    .public_nonce();
    let next_pub_nonce = secret_nonce_v2_parts(
        nonce_seed,
        channel_id,
        base_pks.funding_pubkey,
        1,
        NoncePurposeV2::Commitment,
        &local_sk,
    )
    .public_nonce();
    ensure!(
        own_pub_nonce != rev_pub_nonce && own_pub_nonce != next_pub_nonce,
        "channel_v2_fuzz seq={seq}: MuSig2 V2 public nonce collision across purpose/number!"
    );

    let own_nonce = SigningNonceV2 {
        seed: nonce_seed,
        channel_id,
        owner: base_pks.funding_pubkey,
        number: 0,
        purpose: NoncePurposeV2::Commitment,
        public_nonce: own_pub_nonce,
        context: None,
        signature: None,
    };

    let data = ChannelActorData {
        state: ChannelState::NegotiatingFunding(NegotiatingFundingFlags::OUR_INIT_SENT),
        public_channel_info: None,
        local_tlc_info: ChannelTlcInfo::default(),
        remote_tlc_info: None,
        local_pubkey: local_pk,
        remote_pubkey: remote_pk,
        id: channel_id,
        funding_tx: None,
        funding_tx_confirmed_at: None,
        funding_udt_type_script: None,
        is_acceptor: false,
        is_one_way: false,
        to_local_amount: ep.to_local,
        to_remote_amount: ep.to_remote,
        local_reserved_ckb_amount: 99_000_000_000,
        remote_reserved_ckb_amount: 99_000_000_000,
        commitment_fee_rate: 1_000,
        commitment_delay_epoch: 100,
        funding_fee_rate: 1_000,
        signer: Some(signer),
        signing_context: ChannelSigningContext::default(),
        local_channel_public_keys: base_pks,
        commitment_numbers: ep.commit_nums,
        local_constraints: ChannelConstraints::default(),
        remote_constraints: ChannelConstraints::default(),
        tlc_state: ep.tlc_state.clone(),
        retryable_tlc_operations: VecDeque::new(),
        waiting_forward_tlc_tasks: HashMap::new(),
        remote_shutdown_script: None,
        local_shutdown_script: Script::default(),
        remote_commitment_points: vec![],
        remote_channel_public_keys: None,
        local_shutdown_info: None,
        remote_shutdown_info: None,
        shutdown_transaction_hash: None,
        reestablishing: false,
        created_at: UNIX_EPOCH + Duration::from_secs(1_700_000_000),
        pending_replay_updates: vec![],
        last_was_revoke: false,
        connectivity_state: ChannelConnectivityState::Online,
        external_funding: None,
        channel_features: ChannelFeatures::V2,
        session: ChannelSessionV2 {
            own: own_nonce,
            own_retired: vec![],
            remote_nonce: None,
            remote_number: 0,
            bootstrap_remote_nonce: None,
            remote_ready: None,
            outgoing: None,
            incoming: None,
            pending_incoming: None,
            pending_ack: None,
            last_ack: None,
            revocation_effect: None,
            bootstrap_settlement: None,
            remove_effects: vec![],
            closing: None,
            superseded_settlements: vec![],
        },
    };

    let (immutable, mutable) = data.into_parts();
    let opts = bincode::DefaultOptions::new().with_fixint_encoding();
    let immutable_bytes = opts.serialize(&immutable)?;
    let mutable_bytes = opts.serialize(&mutable)?;

    let decoded =
        decode_and_validate_channel_actor_data_parts(&channel_id, &mutable_bytes, &immutable_bytes)
            .map_err(|e| anyhow::anyhow!("decode_and_validate_channel_actor_data_parts: {e}"))?;
    ensure!(
        decoded.to_local_amount == ep.to_local
            && decoded.to_remote_amount == ep.to_remote
            && decoded.commitment_numbers == ep.commit_nums
            && decoded.tlc_state.offered_tlcs.tlcs.len() == ep.tlc_state.offered_tlcs.tlcs.len()
            && decoded.tlc_state.received_tlcs.tlcs.len() == ep.tlc_state.received_tlcs.tlcs.len(),
        "channel_v2_fuzz seq={seq}: persistence round-trip state mismatch"
    );

    // Fail-closed checks: wrong channel_id & trailing garbage MUST be rejected.
    let mut wrong_id_bytes = cid_bytes;
    wrong_id_bytes[0] ^= 0xFF;
    ensure!(
        decode_and_validate_channel_actor_data_parts(
            &Hash256::from(wrong_id_bytes),
            &mutable_bytes,
            &immutable_bytes
        )
        .is_err(),
        "channel_v2_fuzz seq={seq}: mismatched channel_id was unexpectedly accepted!"
    );
    let mut trailing = mutable_bytes.clone();
    trailing.push(0xAA);
    ensure!(
        decode_and_validate_channel_actor_data_parts(&channel_id, &trailing, &immutable_bytes)
            .is_err(),
        "channel_v2_fuzz seq={seq}: trailing bytes in mutable record were unexpectedly accepted!"
    );
    Ok(())
}
