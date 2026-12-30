//! High-throughput pure in-memory multi-channel V2 synchronization fuzzer.
//!
//! Drives real `fnn` / `fnn::fiber_types` V2 channel primitives (`TlcState`, `CommitmentNumbers`,
//! `ChannelState`, `AddTlc`, `RemoveTlc`, `CommitmentSignedV2`, `RevokeAndAckV2`,
//! `ReestablishChannelV2`, `SigningNonceV2`, `secret_nonce_v2_parts`) across 3–6 interconnected
//! channels (linear, star, and diamond topologies) over a deterministic in-memory message bus with
//! zero Tokio runtime, zero Turmoil networking, and zero SQLite disk I/O.
//!
//! Checks four real-time invariants after every step:
//! 1. Balance + in-flight TLC conservation across both sides' committed views.
//! 2. Commitment number monotonicity across updates, crashes, and `ReestablishChannelV2`.
//! 3. Cross-channel preimage / fail sync consistency and drain-phase liveness (no half-settled
//!    relay or MPP deadlocks).
//! 4. MuSig2 signing nonce uniqueness across all signing rounds and crash recoveries.

#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use anyhow::{bail, Result};
use ckb_types::prelude::*;
use fnn::fiber::types::{
    AddTlc, CommitmentSignedV2, FiberChannelMessage, Hash256, HashAlgorithm, Privkey, Pubkey,
    ReestablishChannelV2, RemoveTlc, RemoveTlcReason, RevokeAndAckV2, TlcErr,
};
use fnn::fiber_types::channel_v2_validation::secret_nonce_v2_parts;
use fnn::fiber_types::gen::fiber as molecule_fiber;
use fnn::fiber_types::{
    AppliedFlags, ChannelState, CloseFlags, CommitmentNumbers, InboundTlcStatus, NoncePurposeV2,
    OutboundTlcStatus, RemoveTlcFulfill, SigningNonceV2, TLCId, TlcErrPacket, TlcErrorCode,
    TlcInfo, TlcState, TlcStatus,
};

use crate::fuzz::{hash_fuzz_state, DeterministicFuzzer, Exhaustigen, FuzzReport};
use crate::prng::{Ratio, SimPrng};

const FUZZER_NAME: &str = "multi_channel_sync";
const DEFAULT_SMOKE_STEPS: usize = 2_000;
const INITIAL_V2_COMMITMENT_NUMBER: u64 = 1;
const BASE_TLC_EXPIRY: u64 = 1_000_000;
const HOP_EXPIRY_DELTA: u64 = 10_000;

/// Multi-channel V2 sync fuzzer registered in [`crate::fuzz::FuzzRunner`].
pub struct MultiChannelSyncFuzzer;

impl DeterministicFuzzer for MultiChannelSyncFuzzer {
    fn name(&self) -> &'static str {
        FUZZER_NAME
    }

    fn description(&self) -> &'static str {
        "Pure in-memory multi-channel V2 sync, relay, MPP, crash/reestablish, and force-close fuzzer"
    }

    fn default_smoke_steps(&self) -> usize {
        DEFAULT_SMOKE_STEPS
    }

    fn run(&self, seed: u64, steps: usize) -> Result<FuzzReport> {
        let mut world = MultiChannelWorld::from_seed(seed);
        world.run_fuzz_steps(steps)?;
        world.drain_and_heal()?;
        world.verify_final_liveness()?;
        Ok(world.into_report(seed, steps))
    }
}

/// Exhaustively enumerates all interleavings of a 2-hop, 3-node (`A - B - C`) critical transition
/// sequence using [`Exhaustigen`], asserting all four invariants on every reachable interleaving.
///
/// Returns the total number of exhaustive interleavings verified.
pub fn run_exhaustigen_small_world() -> Result<u64> {
    let mut g = Exhaustigen::new();
    while !g.done() {
        let hop1_fault = g.gen_int(2);
        let hop2_outcome = g.gen_int(2);
        let settle_fault = g.gen_int(3);
        let reestablish_order = if hop1_fault == 1 || settle_fault == 1 || settle_fault == 2 {
            g.gen_int(2)
        } else {
            0
        };

        let mut world =
            MultiChannelWorld::new_small_world_2hop(0xE0A5_716E_0000_0000 + g.iterations());
        // Step 1: A initiates a 2-hop payment A -> B -> C.
        let payment_id = world.initiate_relay_payment(vec![(0, 0), (1, 0)], 10_000)?;
        world.check_all_invariants()?;

        // Inject hop-1 chaos before A->B settles.
        match hop1_fault {
            0 => {
                // Clean delivery of hop-1 AddTlc + CS + RAA.
                world.deliver_until_idle(32)?;
            }
            1 => {
                // Crash hub B mid-flight while hop-1 CS is in-flight, then reestablish.
                world.deliver_n_messages(1)?;
                world.crash_node_with_order(1, reestablish_order)?;
                world.deliver_until_idle(48)?;
            }
            2 => {
                // Duplicate the head wire message on the bus, then deliver.
                world.duplicate_head_message();
                world.deliver_until_idle(32)?;
            }
            _ => unreachable!(),
        }
        world.check_all_invariants()?;

        // Step 2: Decide hop-2 outcome on B -> C.
        match hop2_outcome {
            0 => {
                // Normal fulfill with real preimage at C.
                world.set_payment_target_outcome(payment_id, TargetOutcome::Fulfill);
                world.deliver_until_idle(16)?;
            }
            1 => {
                // Fail at C with real TlcErrPacket.
                world.set_payment_target_outcome(payment_id, TargetOutcome::Fail);
                world.deliver_until_idle(16)?;
            }
            2 => {
                // Unilateral force-close race on channel B-C while TLC is in-flight.
                world.set_payment_target_outcome(payment_id, TargetOutcome::Fulfill);
                world.deliver_n_messages(1)?;
                world.force_close_channel(1, 0)?;
            }
            _ => unreachable!(),
        }
        world.check_all_invariants()?;

        // Step 3: Inject fault during backward settlement B -> A.
        match settle_fault {
            0 => {
                // Clean backward settlement.
            }
            1 => {
                // Drop one in-flight wire message, then trigger reconnect/reestablish.
                world.drop_head_message();
                world.trigger_channel_reestablish(0, reestablish_order)?;
            }
            2 => {
                // Crash hub B before upstream RemoveTlc completes, then reestablish.
                world.crash_node_with_order(1, reestablish_order)?;
            }
            3 => {
                // Force-close race on upstream channel A-B during backward settlement.
                world.force_close_channel(0, 1)?;
            }
            _ => unreachable!(),
        }

        world.drain_and_heal()?;
        world.verify_final_liveness()?;
    }

    Ok(g.iterations())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TopologyKind {
    Linear,
    Star,
    Diamond,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TargetOutcome {
    Fulfill,
    Fail,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SettlementStatus {
    InFlight,
    Fulfilled,
    Failed,
}

#[derive(Clone, Debug)]
enum WirePayload {
    Channel(FiberChannelMessage),
    /// Carries the real `CommitmentSignedV2` wire message plus the commitment state digest so
    /// the receiver can detect dropped/reordered updates just like real MuSig2 sig verification.
    CommitmentSigned {
        msg: CommitmentSignedV2,
        commitment_digest: [u8; 32],
    },
    RevokeAndAck {
        msg: RevokeAndAckV2,
    },
    ForceCloseNotice {
        preimages: Vec<(Hash256, Hash256)>,
    },
}

#[derive(Clone, Debug)]
struct Envelope {
    seq: u64,
    channel_idx: usize,
    from_side: usize,
    payload: WirePayload,
}

#[derive(Clone, Debug)]
enum ReplayUpdate {
    Add(AddTlc),
    Remove(RemoveTlc),
}

#[derive(Clone, Debug)]
struct CachedOutgoingCs {
    msg: CommitmentSignedV2,
    commitment_digest: [u8; 32],
    updates: Vec<ReplayUpdate>,
}

#[derive(Clone, Debug)]
struct CachedIncomingCs {
    request: CommitmentSignedV2,
    response: RevokeAndAckV2,
}

/// Durable snapshot persisted before sending V2 wire messages.
#[derive(Clone, Debug)]
struct EndpointSnapshot {
    state: ChannelState,
    to_local_amount: u128,
    to_remote_amount: u128,
    tlc_state: TlcState,
    commitment_numbers: CommitmentNumbers,
    own_nonce: SigningNonceV2,
    remote_nonce: [u8; 66],
    pending_outgoing_cs: Option<CachedOutgoingCs>,
    last_incoming_cs: Option<CachedIncomingCs>,
    uncommitted_updates: Vec<ReplayUpdate>,
    retryable_removes: VecDeque<(u64, RemoveTlcReason)>,
    known_preimages: BTreeMap<Hash256, Hash256>,
    /// Durable per-endpoint nonce sequence counter; persisted so crash recovery never reuses a
    /// MuSig2 signing nonce across distinct rounds.
    nonce_seq: u64,
}

#[derive(Clone, Debug)]
struct ChannelEndpoint {
    channel_id: Hash256,
    local_node: usize,
    local_privkey: Privkey,
    local_pubkey: Pubkey,
    remote_pubkey: Pubkey,
    initial_funding_capacity: u128,
    state: ChannelState,
    to_local_amount: u128,
    to_remote_amount: u128,
    tlc_state: TlcState,
    commitment_numbers: CommitmentNumbers,
    own_nonce: SigningNonceV2,
    remote_nonce: [u8; 66],
    pending_outgoing_cs: Option<CachedOutgoingCs>,
    last_incoming_cs: Option<CachedIncomingCs>,
    uncommitted_updates: Vec<ReplayUpdate>,
    retryable_removes: VecDeque<(u64, RemoveTlcReason)>,
    known_preimages: BTreeMap<Hash256, Hash256>,
    nonce_seq: u64,
    crash_epoch: u64,
    reestablishing: bool,
    persisted: EndpointSnapshot,
    high_water_local_commit: u64,
    high_water_remote_commit: u64,
}

impl ChannelEndpoint {
    #[allow(clippy::too_many_arguments)]
    fn new(
        channel_id: Hash256,
        local_node: usize,
        local_privkey: Privkey,
        remote_pubkey: Pubkey,
        to_local_amount: u128,
        to_remote_amount: u128,
        remote_initial_nonce: [u8; 66],
        own_nonce: SigningNonceV2,
    ) -> Self {
        let local_pubkey = local_privkey.pubkey();
        let initial_funding_capacity = to_local_amount + to_remote_amount;
        let commitment_numbers = CommitmentNumbers {
            local: INITIAL_V2_COMMITMENT_NUMBER,
            remote: INITIAL_V2_COMMITMENT_NUMBER,
        };
        let tlc_state = TlcState::default();
        let persisted = EndpointSnapshot {
            state: ChannelState::ChannelReady,
            to_local_amount,
            to_remote_amount,
            tlc_state: tlc_state.clone(),
            commitment_numbers,
            own_nonce: own_nonce.clone(),
            remote_nonce: remote_initial_nonce,
            pending_outgoing_cs: None,
            last_incoming_cs: None,
            uncommitted_updates: Vec::new(),
            retryable_removes: VecDeque::new(),
            known_preimages: BTreeMap::new(),
            nonce_seq: 1,
        };
        Self {
            channel_id,
            local_node,
            local_privkey,
            local_pubkey,
            remote_pubkey,
            initial_funding_capacity,
            state: ChannelState::ChannelReady,
            to_local_amount,
            to_remote_amount,
            tlc_state,
            commitment_numbers,
            own_nonce,
            remote_nonce: remote_initial_nonce,
            pending_outgoing_cs: None,
            last_incoming_cs: None,
            uncommitted_updates: Vec::new(),
            retryable_removes: VecDeque::new(),
            known_preimages: BTreeMap::new(),
            nonce_seq: 1,
            crash_epoch: 0,
            reestablishing: false,
            persisted,
            high_water_local_commit: INITIAL_V2_COMMITMENT_NUMBER,
            high_water_remote_commit: INITIAL_V2_COMMITMENT_NUMBER,
        }
    }

    fn persist_snapshot(&mut self) {
        self.persisted = EndpointSnapshot {
            state: self.state,
            to_local_amount: self.to_local_amount,
            to_remote_amount: self.to_remote_amount,
            tlc_state: self.tlc_state.clone(),
            commitment_numbers: self.commitment_numbers,
            own_nonce: self.own_nonce.clone(),
            remote_nonce: self.remote_nonce,
            pending_outgoing_cs: self.pending_outgoing_cs.clone(),
            last_incoming_cs: self.last_incoming_cs.clone(),
            uncommitted_updates: self.uncommitted_updates.clone(),
            retryable_removes: self.retryable_removes.clone(),
            known_preimages: self.known_preimages.clone(),
            nonce_seq: self.nonce_seq,
        };
    }

    fn restore_from_snapshot(&mut self) {
        self.crash_epoch = self.crash_epoch.wrapping_add(1);
        let snap = self.persisted.clone();
        self.state = snap.state;
        self.to_local_amount = snap.to_local_amount;
        self.to_remote_amount = snap.to_remote_amount;
        self.tlc_state = snap.tlc_state;
        self.commitment_numbers = snap.commitment_numbers;
        self.own_nonce = snap.own_nonce;
        self.remote_nonce = snap.remote_nonce;
        self.pending_outgoing_cs = snap.pending_outgoing_cs;
        self.last_incoming_cs = snap.last_incoming_cs;
        self.uncommitted_updates = snap.uncommitted_updates;
        self.retryable_removes = snap.retryable_removes;
        self.known_preimages = snap.known_preimages;
        // Preserve strictly monotonic durable nonce_seq across crashes.
        self.nonce_seq = self.nonce_seq.max(snap.nonce_seq);
    }

    fn allocate_nonce(
        &mut self,
        owner: Pubkey,
        number: u64,
        purpose: NoncePurposeV2,
    ) -> SigningNonceV2 {
        self.nonce_seq = self.nonce_seq.wrapping_add(1);
        let seed = derive_nonce_seed(
            self.channel_id,
            self.local_node,
            self.crash_epoch,
            self.nonce_seq,
            number,
            purpose,
        );
        let sec = secret_nonce_v2_parts(
            seed,
            self.channel_id,
            owner,
            number,
            purpose,
            &self.local_privkey,
        );
        SigningNonceV2 {
            seed,
            channel_id: self.channel_id,
            owner,
            number,
            purpose,
            public_nonce: sec.public_nonce(),
            context: None,
            signature: None,
        }
    }

    fn active_offered_sum(&self) -> u128 {
        self.tlc_state
            .offered_tlcs
            .tlcs
            .iter()
            .filter(|t| t.outbound_status() != OutboundTlcStatus::RemoveAckConfirmed)
            .map(|t| t.amount)
            .sum()
    }

    fn active_received_sum(&self) -> u128 {
        self.tlc_state
            .received_tlcs
            .tlcs
            .iter()
            .filter(|t| t.inbound_status() != InboundTlcStatus::RemoveAckConfirmed)
            .map(|t| t.amount)
            .sum()
    }

    /// Computes a deterministic digest of the real V2 commitment view (`commitment_signed_tlcs_v2`)
    /// so sender and receiver verify exact agreement on TLCs and effective output balances.
    fn commitment_view_digest(&self, for_remote: bool) -> [u8; 32] {
        let included_ids: BTreeSet<TLCId> = self
            .tlc_state
            .commitment_signed_tlcs_v2(for_remote)
            .map(|tlc| tlc.tlc_id)
            .collect();

        // Compute effective commitment transaction output balances:
        // - TLCs included in this commitment lock funds out of the offerer's output.
        // - Fulfilled TLCs excluded from this commitment (removed before RemoveAckConfirmed
        //   mutates `to_local_amount`/`to_remote_amount`) have already transferred funds to the
        //   receiver in this commitment transaction.
        let mut eff_local = self.to_local_amount;
        let mut eff_remote = self.to_remote_amount;
        for tlc in self.tlc_state.all_tlcs() {
            if included_ids.contains(&tlc.tlc_id) {
                if tlc.is_offered() {
                    eff_local = eff_local.saturating_sub(tlc.amount);
                } else {
                    eff_remote = eff_remote.saturating_sub(tlc.amount);
                }
            } else if matches!(
                tlc.removed_reason,
                Some(RemoveTlcReason::RemoveTlcFulfill(_))
            ) {
                if tlc.is_offered() {
                    eff_local = eff_local.saturating_sub(tlc.amount);
                    eff_remote = eff_remote.saturating_add(tlc.amount);
                } else {
                    eff_local = eff_local.saturating_add(tlc.amount);
                    eff_remote = eff_remote.saturating_sub(tlc.amount);
                }
            }
        }

        let mut hasher = ckb_hash::new_blake2b();
        hasher.update(b"fiber-v2-commit-view:");
        hasher.update(self.channel_id.as_ref());
        // Canonicalize balances in (owner_of_tx, counterparty) order so sender's `for_remote=true`
        // matches receiver's `for_remote=false`.
        let (owner_bal, peer_bal) = if for_remote {
            (eff_remote, eff_local)
        } else {
            (eff_local, eff_remote)
        };
        hasher.update(&owner_bal.to_le_bytes());
        hasher.update(&peer_bal.to_le_bytes());

        let mut canonical_tlcs: Vec<(bool, u64, u128, [u8; 32])> = self
            .tlc_state
            .commitment_signed_tlcs_v2(for_remote)
            .map(|tlc| {
                // Canonicalize direction relative to the commitment owner.
                let offered_by_owner = if for_remote {
                    tlc.is_received()
                } else {
                    tlc.is_offered()
                };
                let hash: [u8; 32] = tlc.payment_hash.into();
                (offered_by_owner, tlc.id(), tlc.amount, hash)
            })
            .collect();
        canonical_tlcs.sort();
        hasher.update(&(canonical_tlcs.len() as u64).to_le_bytes());
        for (offered_by_owner, id, amount, hash) in canonical_tlcs {
            hasher.update(&[u8::from(offered_by_owner)]);
            hasher.update(&id.to_le_bytes());
            hasher.update(&amount.to_le_bytes());
            hasher.update(&hash);
        }
        let mut out = [0u8; 32];
        hasher.finalize(&mut out);
        out
    }

    fn has_pending_commitment_updates(&self) -> bool {
        // Only local updates or accepted peer updates require *us* to send CommitmentSignedV2.
        // `RemoteAnnounced` and `RemoteRemoved` are waiting for the *peer's* CommitmentSignedV2,
        // so sending our own CS for them would spin empty commitment rounds.
        self.tlc_state.offered_tlcs.tlcs.iter().any(|tlc| {
            matches!(
                tlc.outbound_status(),
                OutboundTlcStatus::LocalAnnounced
                    | OutboundTlcStatus::RemoveWaitPrevAck
                    | OutboundTlcStatus::RemoveWaitAck
            )
        }) || self.tlc_state.received_tlcs.tlcs.iter().any(|tlc| {
            matches!(
                tlc.inbound_status(),
                InboundTlcStatus::AnnounceWaitPrevAck
                    | InboundTlcStatus::AnnounceWaitAck
                    | InboundTlcStatus::LocalRemoved
            )
        })
    }

    fn is_closed(&self) -> bool {
        matches!(self.state, ChannelState::Closed(_))
    }
}

#[derive(Clone, Debug)]
struct SimChannel {
    channel_id: Hash256,
    endpoints: [ChannelEndpoint; 2],
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct NonceBinding {
    channel_id: Hash256,
    side: usize,
    commitment_number: u64,
    purpose: u8,
    signing_round: u64,
}

#[derive(Clone, Debug)]
struct RelayLeg {
    channel_idx: usize,
    sender_side: usize,
    tlc_id: Option<u64>,
    status: SettlementStatus,
}

#[derive(Clone, Debug)]
struct TrackedPayment {
    payment_hash: Hash256,
    preimage: Hash256,
    hash_algorithm: HashAlgorithm,
    amount: u128,
    mpp_group_id: Option<u64>,
    target_outcome: TargetOutcome,
    legs: Vec<RelayLeg>,
    terminal_outcome: Option<SettlementStatus>,
    preimage_revealed: bool,
}

#[derive(Clone, Debug)]
struct MppGroup {
    preimage: Hash256,
    total_amount: u128,
    part_payment_ids: Vec<u64>,
    arrived_parts: BTreeSet<u64>,
    decided: Option<TargetOutcome>,
}

#[derive(Default, Clone, Debug)]
struct FuzzMetrics {
    steps_executed: u64,
    tlcs_added: u64,
    tlcs_fulfilled: u64,
    tlcs_failed: u64,
    commitments_signed: u64,
    revokes_acked: u64,
    reestablishes_sent: u64,
    node_crashes: u64,
    force_closes: u64,
    packets_dropped: u64,
    packets_duplicated: u64,
    packets_reordered: u64,
    relays_started: u64,
    mpp_splits_started: u64,
    invariants_checked: u64,
}

/// Pure in-memory multi-channel V2 sync simulation world.
pub(crate) struct MultiChannelWorld {
    prng: SimPrng,
    topology: TopologyKind,
    tick: u64,
    next_envelope_seq: u64,
    next_payment_id: u64,
    next_mpp_group_id: u64,
    next_signing_round: u64,
    channels: Vec<SimChannel>,
    bus: BTreeMap<u64, VecDeque<Envelope>>,
    last_link_tick: BTreeMap<(usize, usize), u64>,
    payments: BTreeMap<u64, TrackedPayment>,
    mpp_groups: BTreeMap<u64, MppGroup>,
    /// Maps `(channel_idx, sender_side, tlc_id, payment_hash)` -> `(payment_id, leg_idx)`.
    /// Including `payment_hash` prevents stale/reused `tlc_id` values after a volatile crash
    /// rollback from being misattributed to a different payment.
    tlc_to_leg: BTreeMap<(usize, usize, u64, Hash256), (u64, usize)>,
    /// Global MuSig2 signing nonce registry for Invariant #4.
    nonce_ledger: BTreeMap<[u8; 66], NonceBinding>,
    /// Set if any nonce reuse is detected (also returned immediately from check_all_invariants).
    nonce_violation: Option<String>,
    /// Groce-style swarm action weights sampled once per seed.
    action_weights: [u64; 8],
    chaos_enabled: bool,
    metrics: FuzzMetrics,
}

impl MultiChannelWorld {
    pub(crate) fn from_seed(seed: u64) -> Self {
        let mut prng = SimPrng::from_seed(seed);
        let topology = match prng.below_u64(3) {
            0 => TopologyKind::Linear,
            1 => TopologyKind::Star,
            _ => TopologyKind::Diamond,
        };
        let edges: Vec<(usize, usize)> = match topology {
            // 3 channels, 4 nodes: A-B-C-D
            TopologyKind::Linear => vec![(0, 1), (1, 2), (2, 3)],
            // 4 channels, 5 nodes: star with hub C (node 2)
            TopologyKind::Star => vec![(0, 2), (1, 2), (2, 3), (2, 4)],
            // 5 or 6 channels, diamond A-B-D / A-C-D (+ B-C, optional D-E)
            TopologyKind::Diamond => {
                if prng.bool() {
                    vec![(0, 1), (1, 3), (0, 2), (2, 3), (1, 2)]
                } else {
                    vec![(0, 1), (1, 3), (0, 2), (2, 3), (1, 2), (3, 4)]
                }
            }
        };
        Self::build(prng, topology, &edges)
    }

    pub(crate) fn new_small_world_2hop(seed: u64) -> Self {
        let prng = SimPrng::from_seed(seed);
        let edges = vec![(0, 1), (1, 2)];
        let mut world = Self::build(prng, TopologyKind::Linear, &edges);
        world.chaos_enabled = false;
        world
    }

    fn build(mut prng: SimPrng, topology: TopologyKind, edges: &[(usize, usize)]) -> Self {
        let node_count = edges
            .iter()
            .flat_map(|&(a, b)| [a, b])
            .max()
            .map_or(0, |m| m + 1);

        let node_privkeys: Vec<Privkey> = (0..node_count)
            .map(|idx| derive_privkey(&mut prng, idx))
            .collect();

        let mut nonce_ledger = BTreeMap::new();
        let mut channels = Vec::with_capacity(edges.len());

        for (ch_idx, &(n0, n1)) in edges.iter().enumerate() {
            let channel_id: Hash256 = prng.random_array::<32>().into();
            let cap_half = prng.range_u64(150_000, 400_000) as u128;
            let pk0 = node_privkeys[n0].pubkey();
            let pk1 = node_privkeys[n1].pubkey();

            let seed0 = derive_nonce_seed(
                channel_id,
                n0,
                0,
                1,
                INITIAL_V2_COMMITMENT_NUMBER,
                NoncePurposeV2::Commitment,
            );
            let nonce0 = SigningNonceV2 {
                seed: seed0,
                channel_id,
                owner: pk0,
                number: INITIAL_V2_COMMITMENT_NUMBER,
                purpose: NoncePurposeV2::Commitment,
                public_nonce: secret_nonce_v2_parts(
                    seed0,
                    channel_id,
                    pk0,
                    INITIAL_V2_COMMITMENT_NUMBER,
                    NoncePurposeV2::Commitment,
                    &node_privkeys[n0],
                )
                .public_nonce(),
                context: None,
                signature: None,
            };

            let seed1 = derive_nonce_seed(
                channel_id,
                n1,
                0,
                1,
                INITIAL_V2_COMMITMENT_NUMBER,
                NoncePurposeV2::Commitment,
            );
            let nonce1 = SigningNonceV2 {
                seed: seed1,
                channel_id,
                owner: pk1,
                number: INITIAL_V2_COMMITMENT_NUMBER,
                purpose: NoncePurposeV2::Commitment,
                public_nonce: secret_nonce_v2_parts(
                    seed1,
                    channel_id,
                    pk1,
                    INITIAL_V2_COMMITMENT_NUMBER,
                    NoncePurposeV2::Commitment,
                    &node_privkeys[n1],
                )
                .public_nonce(),
                context: None,
                signature: None,
            };

            let n0_bytes = nonce0.public_nonce.serialize();
            let n1_bytes = nonce1.public_nonce.serialize();
            nonce_ledger.insert(
                n0_bytes,
                NonceBinding {
                    channel_id,
                    side: 0,
                    commitment_number: INITIAL_V2_COMMITMENT_NUMBER,
                    purpose: purpose_code(NoncePurposeV2::Commitment),
                    signing_round: (ch_idx as u64) * 2 + 1,
                },
            );
            nonce_ledger.insert(
                n1_bytes,
                NonceBinding {
                    channel_id,
                    side: 1,
                    commitment_number: INITIAL_V2_COMMITMENT_NUMBER,
                    purpose: purpose_code(NoncePurposeV2::Commitment),
                    signing_round: (ch_idx as u64) * 2 + 2,
                },
            );

            let ep0 = ChannelEndpoint::new(
                channel_id,
                n0,
                node_privkeys[n0].clone(),
                pk1,
                cap_half,
                cap_half,
                n1_bytes,
                nonce0,
            );
            let ep1 = ChannelEndpoint::new(
                channel_id,
                n1,
                node_privkeys[n1].clone(),
                pk0,
                cap_half,
                cap_half,
                n0_bytes,
                nonce1,
            );

            channels.push(SimChannel {
                channel_id,
                endpoints: [ep0, ep1],
            });
        }

        let action_weights = prng.enum_weights::<8>(5);
        let next_signing_round = (edges.len() as u64) * 2 + 10;

        Self {
            prng,
            topology,
            tick: 0,
            next_envelope_seq: 1,
            next_payment_id: 1,
            next_mpp_group_id: 1,
            next_signing_round,
            channels,
            bus: BTreeMap::new(),
            last_link_tick: BTreeMap::new(),
            payments: BTreeMap::new(),
            mpp_groups: BTreeMap::new(),
            tlc_to_leg: BTreeMap::new(),
            nonce_ledger,
            nonce_violation: None,
            action_weights,
            chaos_enabled: true,
            metrics: FuzzMetrics::default(),
        }
    }

    pub(crate) fn run_fuzz_steps(&mut self, steps: usize) -> Result<()> {
        for _ in 0..steps {
            self.tick += 1;
            self.metrics.steps_executed += 1;

            // Always try to advance at least one due message on the bus so state keeps moving.
            if !self.bus.is_empty() && self.prng.chance(Ratio::new(3, 4)) {
                self.deliver_next_envelope()?;
            }

            let action = self.prng.choose_weighted(&self.action_weights);
            match action {
                0 => {
                    // Deliver up to 2 queued wire messages.
                    self.deliver_next_envelope()?;
                }
                1 => {
                    // Initiate a single-hop or multi-hop relay payment.
                    self.spawn_random_relay_payment()?;
                }
                2 => {
                    // Initiate an MPP split payment across parallel diamond paths (or 2-hop relay).
                    self.spawn_random_mpp_or_relay()?;
                }
                3 => {
                    // Trigger a commitment round on a random open channel with pending updates.
                    let ch_idx = self.prng.index(self.channels.len());
                    let side = self.prng.index(2);
                    self.maybe_send_commitment_signed(ch_idx, side)?;
                }
                4 => {
                    // Reorder / duplicate chaos on the wire bus.
                    if self.chaos_enabled && !self.bus.is_empty() {
                        if self.prng.bool() {
                            self.duplicate_head_message();
                        } else {
                            self.reorder_head_message();
                        }
                    }
                }
                5 => {
                    // Packet drop followed by eventual reestablish.
                    if self.chaos_enabled && !self.bus.is_empty() {
                        self.drop_head_message();
                    }
                }
                6 => {
                    // Node crash & restart with ReestablishChannelV2.
                    if self.chaos_enabled && self.prng.chance(Ratio::new(1, 3)) {
                        let node_count = self.node_count();
                        if node_count > 0 {
                            let node = self.prng.index(node_count);
                            let order = self.prng.below_u64(3) as u32;
                            self.crash_node_with_order(node, order)?;
                        }
                    } else {
                        // Trigger reconnect/reestablish on a random open channel.
                        let ch_idx = self.prng.index(self.channels.len());
                        let order = self.prng.below_u64(3) as u32;
                        self.trigger_channel_reestablish(ch_idx, order)?;
                    }
                }
                7 => {
                    // Rare unilateral force-close race (keep at least 1 channel open if possible
                    // so the remainder of the run continues exercising multi-channel traffic).
                    let open_indices: Vec<usize> = self
                        .channels
                        .iter()
                        .enumerate()
                        .filter(|(_, ch)| {
                            !ch.endpoints[0].is_closed() && !ch.endpoints[1].is_closed()
                        })
                        .map(|(i, _)| i)
                        .collect();
                    if self.chaos_enabled
                        && open_indices.len() > 1
                        && self.prng.chance(Ratio::new(1, 64))
                    {
                        let ch_idx = open_indices[self.prng.index(open_indices.len())];
                        let side = self.prng.index(2);
                        self.force_close_channel(ch_idx, side)?;
                    } else {
                        self.deliver_next_envelope()?;
                    }
                }
                _ => unreachable!(),
            }

            // Periodically reconnect stalled channels during fuzzing so dropped packets heal.
            if self.tick.is_multiple_of(32) {
                for ch_idx in 0..self.channels.len() {
                    if !self.channels[ch_idx].endpoints[0].is_closed()
                        && !self.channels[ch_idx].endpoints[1].is_closed()
                        && (self.channels[ch_idx].endpoints[0].reestablishing
                            || self.channels[ch_idx].endpoints[1].reestablishing
                            || self.channels[ch_idx].endpoints[0].tlc_state.waiting_ack
                            || self.channels[ch_idx].endpoints[1].tlc_state.waiting_ack)
                    {
                        self.trigger_channel_reestablish(ch_idx, 0)?;
                    }
                }
            }

            self.check_all_invariants()?;
        }
        Ok(())
    }

    /// Disables chaos, heals all open channels via `ReestablishChannelV2`, resolves any timed-out
    /// partial MPP groups, and drains the message bus until quiescent.
    pub(crate) fn drain_and_heal(&mut self) -> Result<()> {
        let prev_chaos = self.chaos_enabled;
        self.chaos_enabled = false;

        // Pass 1: Reestablish every non-closed channel so any dropped packets are replayed.
        for ch_idx in 0..self.channels.len() {
            if self.channels[ch_idx].endpoints[0].is_closed()
                || self.channels[ch_idx].endpoints[1].is_closed()
            {
                // Ensure force-close notice is observed by both sides.
                if !self.channels[ch_idx].endpoints[0].is_closed() {
                    self.force_close_channel(ch_idx, 1)?;
                } else if !self.channels[ch_idx].endpoints[1].is_closed() {
                    self.force_close_channel(ch_idx, 0)?;
                }
            } else {
                self.trigger_channel_reestablish(ch_idx, 0)?;
            }
        }
        self.deliver_until_idle(2_000)?;

        // Pass 2: Abort any incomplete MPP groups (MPP timeout retraction) so arrived parts fail
        // cleanly back to the origin.
        let pending_mpp_ids: Vec<u64> = self
            .mpp_groups
            .iter()
            .filter(|(_, g)| g.decided.is_none())
            .map(|(&id, _)| id)
            .collect();
        for group_id in pending_mpp_ids {
            self.decide_mpp_group(group_id, TargetOutcome::Fail)?;
        }
        self.deliver_until_idle(2_000)?;

        // Pass 3: Re-drive committed inbound TLCs, reconcile volatile pre-commit crash drops,
        // and nudge any pending commitment rounds until completely quiescent.
        for _ in 0..16 {
            let mut nudged = false;

            // Reconcile any volatile leg whose pre-commit AddTlc was discarded by a crash.
            let payment_ids: Vec<u64> = self.payments.keys().copied().collect();
            for pid in payment_ids {
                let Some(payment) = self.payments.get(&pid).cloned() else {
                    continue;
                };
                for (leg_idx, leg) in payment.legs.iter().enumerate() {
                    let Some(tid) = leg.tlc_id else {
                        continue;
                    };
                    if leg.status != SettlementStatus::InFlight {
                        continue;
                    }
                    let ch = &self.channels[leg.channel_idx];
                    let sender_ep = &ch.endpoints[leg.sender_side];
                    let recv_ep = &ch.endpoints[1 - leg.sender_side];
                    if sender_ep.is_closed() || recv_ep.is_closed() {
                        continue;
                    }
                    let on_sender = sender_ep.tlc_state.get(&TLCId::Offered(tid)).is_some();
                    let on_recv = recv_ep.tlc_state.get(&TLCId::Received(tid)).is_some();
                    if !on_sender && !on_recv {
                        if let Some(p) = self.payments.get_mut(&pid) {
                            p.legs[leg_idx].tlc_id = None;
                            if leg_idx == 0 {
                                p.legs[0].status = SettlementStatus::Failed;
                                p.terminal_outcome = Some(SettlementStatus::Failed);
                            }
                        }
                        if let Some(gid) = payment.mpp_group_id {
                            self.decide_mpp_group(gid, TargetOutcome::Fail)?;
                        }
                        nudged = true;
                    }
                }
            }

            // Re-drive any committed inbound TLCs that need forwarding or settlement.
            let mut pending_committed = Vec::new();
            for ch_idx in 0..self.channels.len() {
                if self.channels[ch_idx].endpoints[0].is_closed() {
                    continue;
                }
                for side in 0..2 {
                    for tlc in self.channels[ch_idx].endpoints[side]
                        .tlc_state
                        .get_committed_received_tlcs()
                    {
                        pending_committed.push((ch_idx, side, tlc.clone()));
                    }
                }
            }
            for (ch_idx, side, tlc) in pending_committed {
                self.on_inbound_tlc_committed(ch_idx, side, tlc)?;
                nudged = true;
            }

            for ch_idx in 0..self.channels.len() {
                if self.channels[ch_idx].endpoints[0].is_closed() {
                    continue;
                }
                for side in 0..2 {
                    if self.channels[ch_idx].endpoints[side].has_pending_commitment_updates()
                        && !self.channels[ch_idx].endpoints[side].tlc_state.waiting_ack
                    {
                        self.maybe_send_commitment_signed(ch_idx, side)?;
                        nudged = true;
                    }
                }
            }
            if !nudged && self.bus.is_empty() {
                break;
            }
            self.deliver_until_idle(2_000)?;
        }

        self.check_all_invariants()?;
        self.chaos_enabled = prev_chaos;
        Ok(())
    }

    /// Asserts Invariant #3 (Cross-channel Preimage / Fail Sync Liveness) after drain/heal:
    /// every relay and MPP payment must be completely settled (zero half-settled deadlocks).
    pub(crate) fn verify_final_liveness(&mut self) -> Result<()> {
        self.check_all_invariants()?;
        for (&pid, payment) in &self.payments {
            for (leg_idx, leg) in payment.legs.iter().enumerate() {
                if let Some(tid) = leg.tlc_id {
                    if leg.status == SettlementStatus::InFlight {
                        let ch = &self.channels[leg.channel_idx];
                        let s_ep = &ch.endpoints[leg.sender_side];
                        let r_ep = &ch.endpoints[1 - leg.sender_side];
                        let s_tlc = s_ep
                            .tlc_state
                            .get(&TLCId::Offered(tid))
                            .map(|t| t.status.clone());
                        let r_tlc = r_ep
                            .tlc_state
                            .get(&TLCId::Received(tid))
                            .map(|t| t.status.clone());
                        bail!(
                            "cross-channel sync liveness violation: payment {pid} leg {leg_idx} \
                             (channel {}, tid={tid}) remains InFlight after drain_and_heal \
                             (terminal={:?}, legs={:?}, s_state={:?}, r_state={:?}, \
                             s_wait={}, r_wait={}, s_reest={}, r_reest={}, \
                             s_cn=({},{}) r_cn=({},{}), s_tlc={s_tlc:?}, r_tlc={r_tlc:?}, bus={})",
                            leg.channel_idx,
                            payment.terminal_outcome,
                            payment.legs,
                            s_ep.state,
                            r_ep.state,
                            s_ep.tlc_state.waiting_ack,
                            r_ep.tlc_state.waiting_ack,
                            s_ep.reestablishing,
                            r_ep.reestablishing,
                            s_ep.commitment_numbers.get_local(),
                            s_ep.commitment_numbers.get_remote(),
                            r_ep.commitment_numbers.get_local(),
                            r_ep.commitment_numbers.get_remote(),
                            self.bus.len()
                        );
                    }
                }
            }
            // If downstream settled with Fulfilled, upstream must NOT have settled with Failed.
            let mut saw_fulfilled = false;
            let mut saw_failed = false;
            for leg in &payment.legs {
                match leg.status {
                    SettlementStatus::Fulfilled => saw_fulfilled = true,
                    SettlementStatus::Failed => saw_failed = true,
                    SettlementStatus::InFlight => {}
                }
            }
            if saw_fulfilled && saw_failed {
                bail!(
                    "cross-channel sync consistency violation: payment {pid} has mixed \
                     Fulfilled and Failed legs: {:?}",
                    payment.legs
                );
            }
        }

        // Verify MPP groups settled consistently across all parts (never one part Fulfilled and
        // another part Failed).
        for (&gid, group) in &self.mpp_groups {
            let mut any_fulfilled = false;
            let mut any_failed = false;
            for &pid in &group.part_payment_ids {
                if let Some(p) = self.payments.get(&pid) {
                    match p.terminal_outcome {
                        Some(SettlementStatus::Fulfilled) => any_fulfilled = true,
                        Some(SettlementStatus::Failed) => any_failed = true,
                        _ => {}
                    }
                }
            }
            if any_fulfilled && any_failed {
                bail!(
                    "MPP sync consistency violation: group {gid} has mixed Fulfilled and Failed parts"
                );
            }
        }

        self.metrics.invariants_checked += 1;
        Ok(())
    }

    /// Checks all four real-time invariants after every step.
    pub(crate) fn check_all_invariants(&mut self) -> Result<()> {
        // Invariant #4: MuSig2 Nonce Uniqueness.
        if let Some(err) = &self.nonce_violation {
            bail!("MuSig2 nonce reuse violation: {err}");
        }

        for (ch_idx, ch) in self.channels.iter_mut().enumerate() {
            for (side, ep) in ch.endpoints.iter_mut().enumerate() {
                // Invariant #1: Balance + In-flight TLC Conservation.
                let base_sum = ep
                    .to_local_amount
                    .checked_add(ep.to_remote_amount)
                    .ok_or_else(|| {
                        anyhow::anyhow!("balance conservation overflow on ch={ch_idx} side={side}")
                    })?;
                if base_sum != ep.initial_funding_capacity {
                    bail!(
                        "balance conservation violation on ch={ch_idx} side={side}: \
                         to_local({}) + to_remote({}) = {} != initial_capacity({})",
                        ep.to_local_amount,
                        ep.to_remote_amount,
                        base_sum,
                        ep.initial_funding_capacity
                    );
                }

                // Check both own (`for_remote=false`) and peer (`for_remote=true`) V2 commitment views
                // via real `TlcState::commitment_signed_tlcs_v2`.
                for for_remote in [false, true] {
                    let mut offered_sum = 0u128;
                    let mut received_sum = 0u128;
                    for tlc in ep.tlc_state.commitment_signed_tlcs_v2(for_remote) {
                        if tlc.is_offered() {
                            offered_sum = offered_sum.checked_add(tlc.amount).ok_or_else(|| {
                                anyhow::anyhow!(
                                    "offered TLC sum overflow on ch={ch_idx} side={side}"
                                )
                            })?;
                        } else {
                            received_sum =
                                received_sum.checked_add(tlc.amount).ok_or_else(|| {
                                    anyhow::anyhow!(
                                        "received TLC sum overflow on ch={ch_idx} side={side}"
                                    )
                                })?;
                        }
                    }
                    let local_output =
                        ep.to_local_amount.checked_sub(offered_sum).ok_or_else(|| {
                            anyhow::anyhow!(
                                "balance conservation underflow (offered TLCs exceed local balance) \
                                 on ch={ch_idx} side={side} for_remote={for_remote}: \
                                 local={} offered={}",
                                ep.to_local_amount,
                                offered_sum
                            )
                        })?;
                    let remote_output =
                        ep.to_remote_amount
                            .checked_sub(received_sum)
                            .ok_or_else(|| {
                                anyhow::anyhow!(
                                    "balance conservation underflow (received TLCs exceed remote balance) \
                                     on ch={ch_idx} side={side} for_remote={for_remote}: \
                                     remote={} received={}",
                                    ep.to_remote_amount,
                                    received_sum
                                )
                            })?;
                    let total_view = local_output + remote_output + offered_sum + received_sum;
                    if total_view != ep.initial_funding_capacity {
                        bail!(
                            "balance conservation violation in commitment view on ch={ch_idx} \
                             side={side} for_remote={for_remote}: {} != {}",
                            total_view,
                            ep.initial_funding_capacity
                        );
                    }
                }

                // Invariant #2: Commitment Number Monotonicity.
                let cur_local = ep.commitment_numbers.get_local();
                let cur_remote = ep.commitment_numbers.get_remote();
                if cur_local < ep.high_water_local_commit {
                    bail!(
                        "commitment number monotonicity violation on ch={ch_idx} side={side}: \
                         local regressed from {} to {}",
                        ep.high_water_local_commit,
                        cur_local
                    );
                }
                if cur_remote < ep.high_water_remote_commit {
                    bail!(
                        "commitment number monotonicity violation on ch={ch_idx} side={side}: \
                         remote regressed from {} to {}",
                        ep.high_water_remote_commit,
                        cur_remote
                    );
                }
                ep.high_water_local_commit = cur_local;
                ep.high_water_remote_commit = cur_remote;
            }
        }

        // Invariant #3 (safety half checked every step): no payment may simultaneously have a
        // Fulfilled leg and a Failed leg.
        for (&pid, payment) in &self.payments {
            let mut saw_fulfilled = false;
            let mut saw_failed = false;
            for leg in &payment.legs {
                match leg.status {
                    SettlementStatus::Fulfilled => saw_fulfilled = true,
                    SettlementStatus::Failed => saw_failed = true,
                    SettlementStatus::InFlight => {}
                }
            }
            if saw_fulfilled && saw_failed {
                bail!(
                    "cross-channel sync violation on payment {pid}: mixed Fulfilled and Failed legs: \
                     target={:?} mpp={:?} legs={:?}",
                    payment.target_outcome,
                    payment.mpp_group_id,
                    payment.legs
                );
            }
        }

        self.metrics.invariants_checked += 1;
        Ok(())
    }

    fn record_nonce_use(&mut self, pub_nonce_bytes: [u8; 66], binding: NonceBinding) -> Result<()> {
        if let Some(existing) = self.nonce_ledger.get(&pub_nonce_bytes) {
            if existing != &binding {
                let msg = format!(
                    "nonce {:?} reused: existing={existing:?} new={binding:?}",
                    &pub_nonce_bytes[..8]
                );
                self.nonce_violation = Some(msg.clone());
                bail!("MuSig2 nonce reuse violation: {msg}");
            }
        } else {
            self.nonce_ledger.insert(pub_nonce_bytes, binding);
        }
        Ok(())
    }

    fn node_count(&self) -> usize {
        self.channels
            .iter()
            .flat_map(|ch| [ch.endpoints[0].local_node, ch.endpoints[1].local_node])
            .max()
            .map_or(0, |m| m + 1)
    }

    fn spawn_random_relay_payment(&mut self) -> Result<()> {
        let path = match self.topology {
            TopologyKind::Linear => {
                if self.prng.bool() {
                    vec![(0, 0), (1, 0), (2, 0)]
                } else {
                    vec![(2, 1), (1, 1), (0, 1)]
                }
            }
            TopologyKind::Star => {
                let src = self.prng.index(self.channels.len());
                let mut dst = self.prng.index(self.channels.len());
                if dst == src {
                    dst = (dst + 1) % self.channels.len();
                }
                let src_side = if self.channels[src].endpoints[0].local_node == 2 {
                    1
                } else {
                    0
                };
                let dst_side = if self.channels[dst].endpoints[0].local_node == 2 {
                    0
                } else {
                    1
                };
                vec![(src, src_side), (dst, dst_side)]
            }
            TopologyKind::Diamond => {
                if self.prng.bool() {
                    vec![(0, 0), (1, 0)] // A -> B -> D
                } else {
                    vec![(2, 0), (3, 0)] // A -> C -> D
                }
            }
        };
        let amount = self.prng.range_u64(500, 8_000) as u128;
        let _ = self.initiate_relay_payment(path, amount)?;
        Ok(())
    }

    fn spawn_random_mpp_or_relay(&mut self) -> Result<()> {
        if self.topology != TopologyKind::Diamond || self.channels.len() < 4 {
            return self.spawn_random_relay_payment();
        }
        // Check both diamond branches are open before starting an MPP split.
        if self.channels[0].endpoints[0].is_closed()
            || self.channels[1].endpoints[0].is_closed()
            || self.channels[2].endpoints[0].is_closed()
            || self.channels[3].endpoints[0].is_closed()
        {
            return self.spawn_random_relay_payment();
        }

        let part1 = self.prng.range_u64(500, 4_000) as u128;
        let part2 = self.prng.range_u64(500, 4_000) as u128;
        let total_amount = part1 + part2;
        let preimage: Hash256 = self.prng.random_array::<32>().into();
        let hash_algorithm = if self.prng.bool() {
            HashAlgorithm::Sha256
        } else {
            HashAlgorithm::CkbHash
        };
        let payment_hash: Hash256 = hash_algorithm.hash(preimage).into();
        let group_id = self.next_mpp_group_id;
        self.next_mpp_group_id += 1;

        let p1 = self.initiate_payment_internal(
            vec![(0, 0), (1, 0)],
            part1,
            payment_hash,
            preimage,
            hash_algorithm,
            Some(group_id),
            TargetOutcome::Fulfill,
        )?;
        let p2 = self.initiate_payment_internal(
            vec![(2, 0), (3, 0)],
            part2,
            payment_hash,
            preimage,
            hash_algorithm,
            Some(group_id),
            TargetOutcome::Fulfill,
        )?;

        if let (Some(id1), Some(id2)) = (p1, p2) {
            self.metrics.mpp_splits_started += 1;
            self.mpp_groups.insert(
                group_id,
                MppGroup {
                    preimage,
                    total_amount,
                    part_payment_ids: vec![id1, id2],
                    arrived_parts: BTreeSet::new(),
                    decided: None,
                },
            );
        } else {
            // If one split couldn't even launch (e.g., insufficient liquidity), retract the other
            // part immediately as Failed so it won't hang waiting for a missing sibling.
            if let Some(id) = p1.or(p2) {
                if let Some(p) = self.payments.get_mut(&id) {
                    p.mpp_group_id = None;
                    p.target_outcome = TargetOutcome::Fail;
                }
            }
        }
        Ok(())
    }

    pub(crate) fn initiate_relay_payment(
        &mut self,
        path: Vec<(usize, usize)>,
        amount: u128,
    ) -> Result<u64> {
        let preimage: Hash256 = self.prng.random_array::<32>().into();
        let hash_algorithm = if self.prng.bool() {
            HashAlgorithm::Sha256
        } else {
            HashAlgorithm::CkbHash
        };
        let payment_hash: Hash256 = hash_algorithm.hash(preimage).into();
        let target_outcome = if self.prng.chance(Ratio::new(3, 4)) {
            TargetOutcome::Fulfill
        } else {
            TargetOutcome::Fail
        };
        let id = self.initiate_payment_internal(
            path,
            amount,
            payment_hash,
            preimage,
            hash_algorithm,
            None,
            target_outcome,
        )?;
        Ok(id.unwrap_or(0))
    }

    pub(crate) fn set_payment_target_outcome(&mut self, payment_id: u64, outcome: TargetOutcome) {
        if let Some(p) = self.payments.get_mut(&payment_id) {
            p.target_outcome = outcome;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn initiate_payment_internal(
        &mut self,
        path: Vec<(usize, usize)>,
        amount: u128,
        payment_hash: Hash256,
        preimage: Hash256,
        hash_algorithm: HashAlgorithm,
        mpp_group_id: Option<u64>,
        target_outcome: TargetOutcome,
    ) -> Result<Option<u64>> {
        if path.is_empty() {
            return Ok(None);
        }
        let (first_ch, first_side) = path[0];
        let ep = &self.channels[first_ch].endpoints[first_side];
        if ep.state != ChannelState::ChannelReady || ep.reestablishing {
            return Ok(None);
        }
        if ep.active_offered_sum() + amount > ep.to_local_amount {
            return Ok(None);
        }

        let payment_id = self.next_payment_id;
        self.next_payment_id += 1;
        let legs: Vec<RelayLeg> = path
            .iter()
            .map(|&(channel_idx, sender_side)| RelayLeg {
                channel_idx,
                sender_side,
                tlc_id: None,
                status: SettlementStatus::InFlight,
            })
            .collect();

        self.payments.insert(
            payment_id,
            TrackedPayment {
                payment_hash,
                preimage,
                hash_algorithm,
                amount,
                mpp_group_id,
                target_outcome,
                legs,
                terminal_outcome: None,
                preimage_revealed: false,
            },
        );
        self.metrics.relays_started += 1;

        let expiry = BASE_TLC_EXPIRY + (path.len() as u64) * HOP_EXPIRY_DELTA;
        let added = self.send_add_tlc(
            first_ch,
            first_side,
            payment_id,
            0,
            amount,
            payment_hash,
            hash_algorithm,
            expiry,
            None,
        )?;
        if !added {
            self.payments.remove(&payment_id);
            return Ok(None);
        }
        Ok(Some(payment_id))
    }

    #[allow(clippy::too_many_arguments)]
    fn send_add_tlc(
        &mut self,
        ch_idx: usize,
        side: usize,
        payment_id: u64,
        leg_idx: usize,
        amount: u128,
        payment_hash: Hash256,
        hash_algorithm: HashAlgorithm,
        expiry: u64,
        forwarding_tlc: Option<(Hash256, u64)>,
    ) -> Result<bool> {
        let ep = &mut self.channels[ch_idx].endpoints[side];
        if ep.state != ChannelState::ChannelReady || ep.reestablishing || ep.tlc_state.waiting_ack {
            return Ok(false);
        }
        if ep.active_offered_sum() + amount > ep.to_local_amount {
            return Ok(false);
        }

        let tlc_id = ep.tlc_state.get_next_offering();
        ep.tlc_state.increment_offering();
        let tlc = TlcInfo {
            status: TlcStatus::Outbound(OutboundTlcStatus::LocalAnnounced),
            tlc_id: TLCId::Offered(tlc_id),
            amount,
            payment_hash,
            total_amount: None,
            payment_secret: None,
            attempt_id: None,
            expiry,
            hash_algorithm,
            onion_packet: None,
            shared_secret: [0u8; 32],
            is_trampoline_hop: false,
            created_at: ep.commitment_numbers,
            removed_reason: None,
            forwarding_tlc,
            removed_confirmed_at: None,
            applied_flags: AppliedFlags::empty(),
            upstream_tlc_key: None,
        };
        ep.tlc_state.add_offered_tlc(tlc);

        let add_msg = AddTlc {
            channel_id: ep.channel_id,
            tlc_id,
            amount,
            payment_hash,
            expiry,
            hash_algorithm,
            onion_packet: None,
        };
        ep.uncommitted_updates
            .push(ReplayUpdate::Add(add_msg.clone()));

        if let Some(p) = self.payments.get_mut(&payment_id) {
            p.legs[leg_idx].tlc_id = Some(tlc_id);
        }
        self.tlc_to_leg
            .insert((ch_idx, side, tlc_id, payment_hash), (payment_id, leg_idx));
        self.metrics.tlcs_added += 1;

        self.enqueue_message(
            ch_idx,
            side,
            WirePayload::Channel(FiberChannelMessage::AddTlc(add_msg)),
        );
        self.maybe_send_commitment_signed(ch_idx, side)?;
        Ok(true)
    }

    fn send_remove_tlc(
        &mut self,
        ch_idx: usize,
        side: usize,
        tlc_id: u64,
        reason: RemoveTlcReason,
    ) -> Result<()> {
        let ep = &mut self.channels[ch_idx].endpoints[side];
        if ep.is_closed() {
            return Ok(());
        }
        if let RemoveTlcReason::RemoveTlcFulfill(ref f) = reason {
            if let Some(existing) = ep.tlc_state.get(&TLCId::Received(tlc_id)) {
                ep.known_preimages
                    .insert(existing.payment_hash, f.payment_preimage);
            }
        }
        // Respect TlcState's precondition (matching fnn's `retryable_tlc_operations`): never mutate
        // `tlc_state` with a new `LocalRemoved` while `waiting_ack` or `reestablishing` is active.
        if ep.state != ChannelState::ChannelReady || ep.reestablishing || ep.tlc_state.waiting_ack {
            if !ep.retryable_removes.iter().any(|(id, _)| *id == tlc_id) {
                ep.retryable_removes.push_back((tlc_id, reason));
                ep.persist_snapshot();
            }
            return Ok(());
        }
        let Some(existing) = ep.tlc_state.get(&TLCId::Received(tlc_id)) else {
            return Ok(());
        };
        if !matches!(
            existing.inbound_status(),
            InboundTlcStatus::AnnounceWaitPrevAck
                | InboundTlcStatus::AnnounceWaitAck
                | InboundTlcStatus::Committed
        ) {
            return Ok(());
        }
        ep.tlc_state
            .set_received_tlc_removed(tlc_id, reason.clone());

        let remove_msg = RemoveTlc {
            channel_id: ep.channel_id,
            tlc_id,
            reason,
        };
        ep.uncommitted_updates
            .push(ReplayUpdate::Remove(remove_msg.clone()));
        self.enqueue_message(
            ch_idx,
            side,
            WirePayload::Channel(FiberChannelMessage::RemoveTlc(remove_msg)),
        );
        self.maybe_send_commitment_signed(ch_idx, side)?;
        Ok(())
    }

    fn flush_retryable_removes(&mut self, ch_idx: usize, side: usize) -> Result<()> {
        loop {
            let next = {
                let ep = &mut self.channels[ch_idx].endpoints[side];
                if ep.state != ChannelState::ChannelReady
                    || ep.reestablishing
                    || ep.tlc_state.waiting_ack
                {
                    return Ok(());
                }
                ep.retryable_removes.pop_front()
            };
            let Some((tlc_id, reason)) = next else {
                return Ok(());
            };
            self.send_remove_tlc(ch_idx, side, tlc_id, reason)?;
        }
    }

    fn maybe_send_commitment_signed(&mut self, ch_idx: usize, side: usize) -> Result<()> {
        let can_send = {
            let ep = &self.channels[ch_idx].endpoints[side];
            ep.state == ChannelState::ChannelReady
                && !ep.reestablishing
                && !ep.tlc_state.waiting_ack
                && ep.has_pending_commitment_updates()
        };
        if !can_send {
            return Ok(());
        }

        let signing_round = self.next_signing_round;
        self.next_signing_round += 1;

        let (cs_msg, commitment_digest, funding_nonce_bytes, rev_nonce_bytes, channel_id, cs_num) = {
            let ep = &mut self.channels[ch_idx].endpoints[side];
            let cs_num = ep.commitment_numbers.get_local();
            let funding_nonce =
                ep.allocate_nonce(ep.remote_pubkey, cs_num, NoncePurposeV2::Commitment);
            let rev_nonce = ep.allocate_nonce(ep.remote_pubkey, cs_num, NoncePurposeV2::Revocation);
            let funding_nonce_bytes = funding_nonce.public_nonce.serialize();
            let rev_nonce_bytes = rev_nonce.public_nonce.serialize();
            let commitment_digest = ep.commitment_view_digest(true);
            let cs_msg = build_commitment_signed_v2(
                ep.channel_id,
                cs_num,
                commitment_digest,
                funding_nonce_bytes,
                Some(rev_nonce_bytes),
            )?;
            let updates = std::mem::take(&mut ep.uncommitted_updates);
            ep.tlc_state.set_waiting_ack(true);
            ep.pending_outgoing_cs = Some(CachedOutgoingCs {
                msg: cs_msg.clone(),
                commitment_digest,
                updates,
            });
            // Store-before-send: persist durable snapshot before emitting CS on the wire.
            ep.persist_snapshot();
            (
                cs_msg,
                commitment_digest,
                funding_nonce_bytes,
                rev_nonce_bytes,
                ep.channel_id,
                cs_num,
            )
        };

        self.record_nonce_use(
            funding_nonce_bytes,
            NonceBinding {
                channel_id,
                side,
                commitment_number: cs_num,
                purpose: purpose_code(NoncePurposeV2::Commitment),
                signing_round,
            },
        )?;
        self.record_nonce_use(
            rev_nonce_bytes,
            NonceBinding {
                channel_id,
                side,
                commitment_number: cs_num,
                purpose: purpose_code(NoncePurposeV2::Revocation),
                signing_round,
            },
        )?;

        self.metrics.commitments_signed += 1;
        self.enqueue_message(
            ch_idx,
            side,
            WirePayload::CommitmentSigned {
                msg: cs_msg,
                commitment_digest,
            },
        );
        Ok(())
    }

    fn enqueue_message(&mut self, ch_idx: usize, from_side: usize, payload: WirePayload) {
        let delay = if self.chaos_enabled {
            let d = self.prng.below_u64(4);
            if d > 0 {
                self.metrics.packets_reordered += 1;
            }
            d
        } else {
            0
        };
        // Preserve per-direction TCP FIFO ordering while allowing arbitrary reordering across
        // opposite directions of a channel and across distinct channels.
        let prev_tick = self
            .last_link_tick
            .get(&(ch_idx, from_side))
            .copied()
            .unwrap_or(0);
        let deliver_tick = (self.tick + delay).max(prev_tick);
        self.last_link_tick
            .insert((ch_idx, from_side), deliver_tick);
        let seq = self.next_envelope_seq;
        self.next_envelope_seq += 1;
        self.bus
            .entry(deliver_tick)
            .or_default()
            .push_back(Envelope {
                seq,
                channel_idx: ch_idx,
                from_side,
                payload,
            });
    }

    fn pop_next_envelope(&mut self) -> Option<Envelope> {
        let first_tick = *self.bus.keys().next()?;
        let env = self.bus.get_mut(&first_tick)?.pop_front();
        if self.bus.get(&first_tick).is_some_and(VecDeque::is_empty) {
            self.bus.remove(&first_tick);
        }
        env
    }

    pub(crate) fn duplicate_head_message(&mut self) {
        let Some(&first_tick) = self.bus.keys().next() else {
            return;
        };
        let Some(front) = self.bus.get(&first_tick).and_then(VecDeque::front).cloned() else {
            return;
        };
        let mut dup = front;
        dup.seq = self.next_envelope_seq;
        self.next_envelope_seq += 1;
        self.bus.entry(first_tick + 1).or_default().push_back(dup);
        self.metrics.packets_duplicated += 1;
    }

    fn reorder_head_message(&mut self) {
        if let Some(env) = self.pop_next_envelope() {
            let target_tick = self.tick + 2;
            self.bus.entry(target_tick).or_default().push_back(env);
            self.metrics.packets_reordered += 1;
        }
    }

    pub(crate) fn drop_head_message(&mut self) {
        if self.pop_next_envelope().is_some() {
            self.metrics.packets_dropped += 1;
        }
    }

    pub(crate) fn deliver_n_messages(&mut self, max_count: usize) -> Result<()> {
        for _ in 0..max_count {
            if !self.deliver_next_envelope()? {
                break;
            }
        }
        Ok(())
    }

    pub(crate) fn deliver_until_idle(&mut self, max_messages: usize) -> Result<()> {
        for _ in 0..max_messages {
            if !self.deliver_next_envelope()? {
                break;
            }
        }
        Ok(())
    }

    fn deliver_next_envelope(&mut self) -> Result<bool> {
        let Some(env) = self.pop_next_envelope() else {
            return Ok(false);
        };
        let to_side = 1 - env.from_side;
        match env.payload {
            WirePayload::Channel(FiberChannelMessage::AddTlc(add)) => {
                self.handle_add_tlc(env.channel_idx, to_side, add)?;
            }
            WirePayload::Channel(FiberChannelMessage::RemoveTlc(rem)) => {
                self.handle_remove_tlc(env.channel_idx, to_side, rem)?;
            }
            WirePayload::Channel(FiberChannelMessage::ReestablishChannelV2(re)) => {
                self.handle_reestablish_v2(env.channel_idx, to_side, re)?;
            }
            WirePayload::CommitmentSigned {
                msg,
                commitment_digest,
            } => {
                self.handle_commitment_signed_v2(env.channel_idx, to_side, msg, commitment_digest)?;
            }
            WirePayload::RevokeAndAck { msg } => {
                self.handle_revoke_and_ack_v2(env.channel_idx, to_side, msg)?;
            }
            WirePayload::ForceCloseNotice { preimages } => {
                self.handle_force_close_notice(env.channel_idx, to_side, preimages)?;
            }
            WirePayload::Channel(_) => {}
        }
        Ok(true)
    }

    fn handle_add_tlc(&mut self, ch_idx: usize, side: usize, add: AddTlc) -> Result<()> {
        let ep = &mut self.channels[ch_idx].endpoints[side];
        if ep.state != ChannelState::ChannelReady || ep.reestablishing {
            return Ok(());
        }
        let expected_id = ep.tlc_state.get_next_received();
        if add.tlc_id < expected_id {
            // Idempotent duplicate AddTlc.
            return Ok(());
        }
        if add.tlc_id > expected_id {
            // Out-of-order AddTlc (gap); will be recovered on ReestablishChannelV2.
            return Ok(());
        }
        if ep.active_received_sum() + add.amount > ep.to_remote_amount {
            return Ok(());
        }
        let tlc = TlcInfo {
            status: TlcStatus::Inbound(InboundTlcStatus::RemoteAnnounced),
            tlc_id: TLCId::Received(add.tlc_id),
            amount: add.amount,
            payment_hash: add.payment_hash,
            total_amount: None,
            payment_secret: None,
            attempt_id: None,
            expiry: add.expiry,
            hash_algorithm: add.hash_algorithm,
            onion_packet: add.onion_packet,
            shared_secret: [0u8; 32],
            is_trampoline_hop: false,
            created_at: ep.commitment_numbers,
            removed_reason: None,
            forwarding_tlc: None,
            removed_confirmed_at: None,
            applied_flags: AppliedFlags::empty(),
            upstream_tlc_key: None,
        };
        ep.tlc_state.add_received_tlc(tlc);
        ep.tlc_state.increment_received();
        Ok(())
    }

    fn handle_remove_tlc(&mut self, ch_idx: usize, side: usize, rem: RemoveTlc) -> Result<()> {
        let ep = &mut self.channels[ch_idx].endpoints[side];
        if ep.state != ChannelState::ChannelReady || ep.reestablishing {
            return Ok(());
        }
        let Some(existing) = ep.tlc_state.get(&TLCId::Offered(rem.tlc_id)) else {
            return Ok(());
        };
        if !matches!(
            existing.outbound_status(),
            OutboundTlcStatus::LocalAnnounced | OutboundTlcStatus::Committed
        ) {
            // Duplicate RemoveTlc.
            return Ok(());
        }
        if let RemoveTlcReason::RemoveTlcFulfill(ref f) = rem.reason {
            let computed: Hash256 = existing.hash_algorithm.hash(f.payment_preimage).into();
            if computed != existing.payment_hash {
                bail!("invalid preimage in RemoveTlc on ch={ch_idx} side={side}");
            }
            ep.known_preimages
                .insert(existing.payment_hash, f.payment_preimage);
        }
        ep.tlc_state.set_offered_tlc_removed(rem.tlc_id, rem.reason);
        Ok(())
    }

    fn handle_commitment_signed_v2(
        &mut self,
        ch_idx: usize,
        side: usize,
        cs: CommitmentSignedV2,
        expected_digest: [u8; 32],
    ) -> Result<()> {
        // Check closed / reestablishing / idempotent duplicate replay first.
        let cached_replay = {
            let ep = &self.channels[ch_idx].endpoints[side];
            if ep.state != ChannelState::ChannelReady || ep.reestablishing {
                return Ok(());
            }
            if let Some(last) = &ep.last_incoming_cs {
                if last.request.commitment_number == cs.commitment_number {
                    if last.request == cs {
                        Some(last.response.clone())
                    } else {
                        return Ok(());
                    }
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some(ack_msg) = cached_replay {
            // Exact idempotent replay of cached RevokeAndAckV2 (same signing round).
            self.enqueue_message(ch_idx, side, WirePayload::RevokeAndAck { msg: ack_msg });
            return Ok(());
        }

        let current_remote = self.channels[ch_idx].endpoints[side]
            .commitment_numbers
            .get_remote();
        if cs.commitment_number != current_remote {
            // Stale or future commitment number -> wait for ReestablishChannelV2.
            return Ok(());
        }

        // Verify local commitment view matches sender's signed commitment digest.
        let local_digest = self.channels[ch_idx].endpoints[side].commitment_view_digest(false);
        if local_digest != expected_digest {
            // Missing or out-of-sync AddTlc/RemoveTlc (e.g., dropped packet): disconnect both
            // sides (discarding volatile uncommitted state) and trigger ReestablishChannelV2.
            self.channels[ch_idx].endpoints[0].restore_from_snapshot();
            self.channels[ch_idx].endpoints[1].restore_from_snapshot();
            self.trigger_channel_reestablish(ch_idx, 0)?;
            return Ok(());
        }

        let signing_round = self.next_signing_round;
        self.next_signing_round += 1;

        let (ack_msg, rev_nonce_bytes, next_nonce_bytes, channel_id, next_remote_num) = {
            let ep = &mut self.channels[ch_idx].endpoints[side];
            ep.tlc_state.update_for_commitment_signed();
            ep.commitment_numbers.increment_remote();
            let next_remote_num = ep.commitment_numbers.get_remote();

            let rev_nonce = ep.allocate_nonce(
                ep.local_pubkey,
                cs.commitment_number,
                NoncePurposeV2::Revocation,
            );
            let next_own_nonce =
                ep.allocate_nonce(ep.local_pubkey, next_remote_num, NoncePurposeV2::Commitment);
            let rev_nonce_bytes = rev_nonce.public_nonce.serialize();
            let next_nonce_bytes = next_own_nonce.public_nonce.serialize();

            let ack_msg = build_revoke_and_ack_v2(
                ep.channel_id,
                cs.commitment_number,
                local_digest,
                rev_nonce_bytes,
                ep.local_pubkey,
                next_nonce_bytes,
            )?;
            ep.own_nonce = next_own_nonce;
            ep.last_incoming_cs = Some(CachedIncomingCs {
                request: cs.clone(),
                response: ack_msg.clone(),
            });
            // Store-before-send: persist accepted incoming commitment before emitting RAA.
            ep.persist_snapshot();
            (
                ack_msg,
                rev_nonce_bytes,
                next_nonce_bytes,
                ep.channel_id,
                next_remote_num,
            )
        };

        self.record_nonce_use(
            rev_nonce_bytes,
            NonceBinding {
                channel_id,
                side,
                commitment_number: cs.commitment_number,
                purpose: purpose_code(NoncePurposeV2::Revocation),
                signing_round,
            },
        )?;
        self.record_nonce_use(
            next_nonce_bytes,
            NonceBinding {
                channel_id,
                side,
                commitment_number: next_remote_num,
                purpose: purpose_code(NoncePurposeV2::Commitment),
                signing_round,
            },
        )?;

        self.enqueue_message(ch_idx, side, WirePayload::RevokeAndAck { msg: ack_msg });
        self.maybe_send_commitment_signed(ch_idx, side)?;
        Ok(())
    }

    fn handle_revoke_and_ack_v2(
        &mut self,
        ch_idx: usize,
        side: usize,
        ack: RevokeAndAckV2,
    ) -> Result<()> {
        let (newly_committed_received, newly_removed_offered, newly_removed_received) = {
            let ep = &mut self.channels[ch_idx].endpoints[side];
            if ep.state != ChannelState::ChannelReady || ep.reestablishing {
                return Ok(());
            }
            if !ep.tlc_state.waiting_ack
                || ack.commitment_number != ep.commitment_numbers.get_local()
            {
                // Duplicate or stale RAA.
                return Ok(());
            }

            ep.commitment_numbers.increment_local();
            ep.tlc_state
                .update_for_revoke_and_ack(ep.commitment_numbers);
            ep.tlc_state.set_waiting_ack(false);
            ep.remote_nonce = ack.next_commitment_nonce.serialize();
            ep.pending_outgoing_cs = None;

            let mut removed_offered = Vec::new();
            let mut removed_received = Vec::new();
            for tlc in ep.tlc_state.all_tlcs() {
                match &tlc.status {
                    TlcStatus::Outbound(OutboundTlcStatus::RemoveAckConfirmed) => {
                        removed_offered.push(tlc.clone());
                    }
                    TlcStatus::Inbound(InboundTlcStatus::RemoveAckConfirmed) => {
                        removed_received.push(tlc.clone());
                    }
                    _ => {}
                }
            }

            for tlc in removed_offered.iter().chain(removed_received.iter()) {
                if let Some(RemoveTlcReason::RemoveTlcFulfill(ref f)) = tlc.removed_reason {
                    let computed: Hash256 = tlc.hash_algorithm.hash(f.payment_preimage).into();
                    if computed != tlc.payment_hash {
                        bail!("preimage mismatch on confirmed TLC removal");
                    }
                    if tlc.is_offered() {
                        ep.to_local_amount = ep
                            .to_local_amount
                            .checked_sub(tlc.amount)
                            .ok_or_else(|| anyhow::anyhow!("local balance underflow on fulfill"))?;
                        ep.to_remote_amount = ep
                            .to_remote_amount
                            .checked_add(tlc.amount)
                            .ok_or_else(|| anyhow::anyhow!("remote balance overflow on fulfill"))?;
                    } else {
                        ep.to_local_amount = ep
                            .to_local_amount
                            .checked_add(tlc.amount)
                            .ok_or_else(|| anyhow::anyhow!("local balance overflow on fulfill"))?;
                        ep.to_remote_amount =
                            ep.to_remote_amount.checked_sub(tlc.amount).ok_or_else(|| {
                                anyhow::anyhow!("remote balance underflow on fulfill")
                            })?;
                    }
                }
                ep.tlc_state.apply_remove_tlc(tlc.tlc_id);
            }

            let committed_received: Vec<TlcInfo> = ep
                .tlc_state
                .get_committed_received_tlcs()
                .cloned()
                .collect();

            ep.persist_snapshot();
            (committed_received, removed_offered, removed_received)
        };

        self.metrics.revokes_acked += 1;

        // Propagate downstream removals (Fulfill / Fail) upstream across channels!
        for tlc in newly_removed_offered {
            let reason = tlc.removed_reason.clone().expect("removed_reason set");
            match &reason {
                RemoveTlcReason::RemoveTlcFulfill(_) => self.metrics.tlcs_fulfilled += 1,
                RemoveTlcReason::RemoveTlcFail(_) => self.metrics.tlcs_failed += 1,
            }
            self.on_outbound_tlc_settled(ch_idx, side, tlc.id(), tlc.payment_hash, reason)?;
        }
        for tlc in newly_removed_received {
            let _ = tlc;
        }

        // Advance committed inbound TLCs (forward to next hop, or settle at destination / MPP hub).
        for tlc in newly_committed_received {
            self.on_inbound_tlc_committed(ch_idx, side, tlc)?;
        }

        self.flush_retryable_removes(ch_idx, side)?;
        self.maybe_send_commitment_signed(ch_idx, side)?;
        Ok(())
    }

    fn on_inbound_tlc_committed(&mut self, ch_idx: usize, side: usize, tlc: TlcInfo) -> Result<()> {
        // Never forward or double-settle an inbound TLC already queued for removal.
        if self.channels[ch_idx].endpoints[side]
            .retryable_removes
            .iter()
            .any(|(id, _)| *id == tlc.id())
        {
            return Ok(());
        }
        let sender_side = 1 - side;
        let Some(&(payment_id, leg_idx)) =
            self.tlc_to_leg
                .get(&(ch_idx, sender_side, tlc.id(), tlc.payment_hash))
        else {
            return Ok(());
        };
        let Some(payment) = self.payments.get(&payment_id).cloned() else {
            return Ok(());
        };

        // Intermediate relay hop?
        if leg_idx + 1 < payment.legs.len() {
            let next_leg = &payment.legs[leg_idx + 1];
            // If downstream already settled (e.g., while hub was crashed/reestablishing),
            // propagate that exact settlement upstream right now!
            match next_leg.status {
                SettlementStatus::Fulfilled => {
                    let reason = RemoveTlcReason::RemoveTlcFulfill(RemoveTlcFulfill {
                        payment_preimage: payment.preimage,
                    });
                    self.send_remove_tlc(ch_idx, side, tlc.id(), reason)?;
                    return Ok(());
                }
                SettlementStatus::Failed => {
                    let reason = make_fail_reason(TlcErrorCode::TemporaryChannelFailure);
                    self.send_remove_tlc(ch_idx, side, tlc.id(), reason)?;
                    return Ok(());
                }
                SettlementStatus::InFlight => {}
            }
            if let Some(existing_tid) = next_leg.tlc_id {
                let next_ep = &self.channels[next_leg.channel_idx].endpoints[next_leg.sender_side];
                let still_present = next_ep
                    .tlc_state
                    .get(&TLCId::Offered(existing_tid))
                    .is_some();
                if still_present {
                    // Already forwarded and still active.
                    return Ok(());
                }
                // Lost volatile AddTlc across a crash before persistence: clear and re-forward.
                if let Some(p) = self.payments.get_mut(&payment_id) {
                    p.legs[leg_idx + 1].tlc_id = None;
                }
            }
            let next_ch = next_leg.channel_idx;
            let next_side = next_leg.sender_side;
            // If the downstream channel is temporarily busy (waiting_ack or reestablishing),
            // defer forwarding until it becomes ready rather than prematurely failing upstream.
            let (next_closed, next_busy) = {
                let next_ep = &self.channels[next_ch].endpoints[next_side];
                (
                    next_ep.is_closed(),
                    next_ep.reestablishing || next_ep.tlc_state.waiting_ack,
                )
            };
            if next_busy && !next_closed {
                return Ok(());
            }
            let next_expiry = tlc.expiry.saturating_sub(HOP_EXPIRY_DELTA);
            let upstream_ch_id = self.channels[ch_idx].channel_id;
            let forwarded = self.send_add_tlc(
                next_ch,
                next_side,
                payment_id,
                leg_idx + 1,
                payment.amount,
                payment.payment_hash,
                payment.hash_algorithm,
                next_expiry,
                Some((upstream_ch_id, tlc.id())),
            )?;
            if !forwarded {
                // Downstream channel is closed or lacks liquidity -> immediately fail upstream!
                let fail_reason = make_fail_reason(TlcErrorCode::TemporaryChannelFailure);
                self.send_remove_tlc(ch_idx, side, tlc.id(), fail_reason)?;
            }
            return Ok(());
        }

        // Final destination hop!
        if let Some(group_id) = payment.mpp_group_id {
            let ready_decision = if let Some(group) = self.mpp_groups.get_mut(&group_id) {
                group.arrived_parts.insert(payment_id);
                if let Some(decided) = group.decided {
                    Some(decided)
                } else {
                    let arrived_sum: u128 = group
                        .arrived_parts
                        .iter()
                        .filter_map(|pid| self.payments.get(pid).map(|p| p.amount))
                        .sum();
                    if arrived_sum >= group.total_amount {
                        Some(TargetOutcome::Fulfill)
                    } else {
                        None
                    }
                }
            } else {
                None
            };
            if let Some(decision) = ready_decision {
                self.decide_mpp_group(group_id, decision)?;
            }
        } else {
            let upstream_failed = payment
                .legs
                .iter()
                .any(|l| l.status == SettlementStatus::Failed);
            let reason = match payment.target_outcome {
                TargetOutcome::Fulfill if !upstream_failed => {
                    if let Some(p) = self.payments.get_mut(&payment_id) {
                        p.preimage_revealed = true;
                    }
                    RemoveTlcReason::RemoveTlcFulfill(RemoveTlcFulfill {
                        payment_preimage: payment.preimage,
                    })
                }
                _ => make_fail_reason(TlcErrorCode::IncorrectOrUnknownPaymentDetails),
            };
            self.send_remove_tlc(ch_idx, side, tlc.id(), reason)?;
        }
        Ok(())
    }

    fn decide_mpp_group(&mut self, group_id: u64, decision: TargetOutcome) -> Result<()> {
        let (part_ids, preimage) = {
            let Some(group) = self.mpp_groups.get_mut(&group_id) else {
                return Ok(());
            };
            if group.decided.is_some() && group.decided != Some(decision) {
                return Ok(());
            }
            group.decided = Some(decision);
            (group.part_payment_ids.clone(), group.preimage)
        };

        for pid in part_ids {
            if decision == TargetOutcome::Fulfill {
                if let Some(p) = self.payments.get_mut(&pid) {
                    p.preimage_revealed = true;
                }
            }
            let Some(payment) = self.payments.get(&pid).cloned() else {
                continue;
            };
            let Some(last_leg) = payment.legs.last() else {
                continue;
            };
            if let Some(tlc_id) = last_leg.tlc_id {
                let recv_side = 1 - last_leg.sender_side;
                let reason = match decision {
                    TargetOutcome::Fulfill => RemoveTlcReason::RemoveTlcFulfill(RemoveTlcFulfill {
                        payment_preimage: preimage,
                    }),
                    TargetOutcome::Fail => make_fail_reason(TlcErrorCode::HoldTlcTimeout),
                };
                self.send_remove_tlc(last_leg.channel_idx, recv_side, tlc_id, reason)?;
            }
        }
        Ok(())
    }

    fn on_outbound_tlc_settled(
        &mut self,
        ch_idx: usize,
        side: usize,
        tlc_id: u64,
        payment_hash: Hash256,
        reason: RemoveTlcReason,
    ) -> Result<()> {
        let Some(&(payment_id, leg_idx)) =
            self.tlc_to_leg.get(&(ch_idx, side, tlc_id, payment_hash))
        else {
            return Ok(());
        };
        let status = match &reason {
            RemoveTlcReason::RemoveTlcFulfill(_) => SettlementStatus::Fulfilled,
            RemoveTlcReason::RemoveTlcFail(_) => SettlementStatus::Failed,
        };

        let (upstream_leg, mpp_group_id) = {
            let Some(payment) = self.payments.get_mut(&payment_id) else {
                return Ok(());
            };
            payment.legs[leg_idx].status = status;
            if leg_idx == 0 {
                payment.terminal_outcome = Some(status);
            }
            let up = if leg_idx > 0 {
                Some(payment.legs[leg_idx - 1].clone())
            } else {
                None
            };
            (up, payment.mpp_group_id)
        };

        // If an MPP part failed before the group was fulfilled, retract the whole MPP group.
        if status == SettlementStatus::Failed {
            if let Some(group_id) = mpp_group_id {
                let should_retract = self
                    .mpp_groups
                    .get(&group_id)
                    .is_some_and(|g| g.decided.is_none());
                if should_retract {
                    self.decide_mpp_group(group_id, TargetOutcome::Fail)?;
                }
            }
        }

        // Propagate settlement upstream to previous hop!
        if let Some(up) = upstream_leg {
            if let Some(up_tlc_id) = up.tlc_id {
                let up_recv_side = 1 - up.sender_side;
                if self.channels[up.channel_idx].endpoints[up_recv_side].is_closed() {
                    // Upstream channel already force-closed: record matching on-chain settlement.
                    if let Some(p) = self.payments.get_mut(&payment_id) {
                        p.legs[leg_idx - 1].status = status;
                        if leg_idx - 1 == 0 {
                            p.terminal_outcome = Some(status);
                        }
                    }
                } else {
                    self.send_remove_tlc(up.channel_idx, up_recv_side, up_tlc_id, reason)?;
                }
            }
        }
        Ok(())
    }

    pub(crate) fn crash_node_with_order(
        &mut self,
        node: usize,
        reestablish_order: u32,
    ) -> Result<()> {
        let affected: Vec<(usize, usize)> = self
            .channels
            .iter()
            .enumerate()
            .filter_map(|(ch_idx, ch)| {
                if ch.endpoints[0].local_node == node && !ch.endpoints[0].is_closed() {
                    Some((ch_idx, 0))
                } else if ch.endpoints[1].local_node == node && !ch.endpoints[1].is_closed() {
                    Some((ch_idx, 1))
                } else {
                    None
                }
            })
            .collect();

        if affected.is_empty() {
            return Ok(());
        }
        self.metrics.node_crashes += 1;

        for (ch_idx, side) in affected {
            self.channels[ch_idx].endpoints[side].restore_from_snapshot();
            self.trigger_channel_reestablish(ch_idx, reestablish_order)?;
        }
        Ok(())
    }

    fn flush_channel_bus(&mut self, ch_idx: usize) {
        for queue in self.bus.values_mut() {
            queue.retain(|env| env.channel_idx != ch_idx);
        }
        self.bus.retain(|_, queue| !queue.is_empty());
        self.last_link_tick.remove(&(ch_idx, 0));
        self.last_link_tick.remove(&(ch_idx, 1));
    }

    pub(crate) fn trigger_channel_reestablish(&mut self, ch_idx: usize, order: u32) -> Result<()> {
        if self.channels[ch_idx].endpoints[0].is_closed()
            || self.channels[ch_idx].endpoints[1].is_closed()
        {
            return Ok(());
        }
        // Teardown old TCP stream segments before starting a fresh ReestablishChannelV2 handshake.
        self.flush_channel_bus(ch_idx);
        self.channels[ch_idx].endpoints[0].restore_from_snapshot();
        self.channels[ch_idx].endpoints[1].restore_from_snapshot();
        match order {
            0 => {
                self.send_reestablish_from(ch_idx, 0)?;
                self.send_reestablish_from(ch_idx, 1)?;
            }
            1 => {
                self.send_reestablish_from(ch_idx, 1)?;
                self.send_reestablish_from(ch_idx, 0)?;
            }
            _ => {
                // Crossed simultaneous reestablish (both enqueue at same tick).
                self.send_reestablish_from(ch_idx, 0)?;
                self.send_reestablish_from(ch_idx, 1)?;
            }
        }
        Ok(())
    }

    fn send_reestablish_from(&mut self, ch_idx: usize, side: usize) -> Result<()> {
        if self.channels[ch_idx].endpoints[side].is_closed() {
            return Ok(());
        }
        let signing_round = self.next_signing_round;
        self.next_signing_round += 1;

        let (msg, nonce_bytes, channel_id, next_commit_num) = {
            let ep = &mut self.channels[ch_idx].endpoints[side];
            ep.reestablishing = true;
            let next_commit_num = ep.commitment_numbers.get_remote();
            // Rotate own commitment verification nonce on reconnect/reestablish.
            let rotated =
                ep.allocate_nonce(ep.local_pubkey, next_commit_num, NoncePurposeV2::Commitment);
            let nonce_bytes = rotated.public_nonce.serialize();
            ep.own_nonce = rotated.clone();
            ep.persist_snapshot();

            let msg = ReestablishChannelV2 {
                channel_id: ep.channel_id,
                next_commitment_number: next_commit_num,
                next_ack_number: ep.commitment_numbers.get_local(),
                next_local_commitment_nonce: rotated.public_nonce,
            };
            (msg, nonce_bytes, ep.channel_id, next_commit_num)
        };

        self.record_nonce_use(
            nonce_bytes,
            NonceBinding {
                channel_id,
                side,
                commitment_number: next_commit_num,
                purpose: purpose_code(NoncePurposeV2::Commitment),
                signing_round,
            },
        )?;

        self.metrics.reestablishes_sent += 1;
        self.enqueue_message(
            ch_idx,
            side,
            WirePayload::Channel(FiberChannelMessage::ReestablishChannelV2(msg)),
        );
        Ok(())
    }

    fn handle_reestablish_v2(
        &mut self,
        ch_idx: usize,
        side: usize,
        peer_msg: ReestablishChannelV2,
    ) -> Result<()> {
        if self.channels[ch_idx].endpoints[side].is_closed() {
            let preimages: Vec<(Hash256, Hash256)> = self.channels[ch_idx].endpoints[side]
                .known_preimages
                .iter()
                .map(|(&h, &p)| (h, p))
                .collect();
            self.enqueue_message(ch_idx, side, WirePayload::ForceCloseNotice { preimages });
            return Ok(());
        }

        let need_reply = !self.channels[ch_idx].endpoints[side].reestablishing;
        if need_reply {
            self.send_reestablish_from(ch_idx, side)?;
        }

        let (replay_outgoing, replay_ack, replay_uncommitted, newly_committed_received) = {
            let ep = &mut self.channels[ch_idx].endpoints[side];
            ep.remote_nonce = peer_msg.next_local_commitment_nonce.serialize();
            ep.reestablishing = false;

            // If peer expects our outgoing CS (they haven't accepted it yet), replay its updates + CS.
            // If a crossed incoming commitment changed our `commitment_view_digest(true)` since the
            // original CS was built (Fiber V2 `prepare_outgoing_v2_with_replace`), re-sign the same
            // commitment number with fresh MuSig2 nonces so both peers agree on the commitment view.
            struct ResignedNonces {
                funding: [u8; 66],
                revocation: [u8; 66],
                channel_id: Hash256,
                cs_num: u64,
                signing_round: u64,
            }
            let mut resigned_nonces: Option<ResignedNonces> = None;
            let replay_outgoing = if let Some(mut out) = ep.pending_outgoing_cs.take() {
                let res = if out.msg.commitment_number == peer_msg.next_commitment_number {
                    let current_digest = ep.commitment_view_digest(true);
                    if out.commitment_digest != current_digest {
                        let cs_num = out.msg.commitment_number;
                        let funding_nonce =
                            ep.allocate_nonce(ep.remote_pubkey, cs_num, NoncePurposeV2::Commitment);
                        let rev_nonce =
                            ep.allocate_nonce(ep.remote_pubkey, cs_num, NoncePurposeV2::Revocation);
                        let f_bytes = funding_nonce.public_nonce.serialize();
                        let r_bytes = rev_nonce.public_nonce.serialize();
                        let new_cs = build_commitment_signed_v2(
                            ep.channel_id,
                            cs_num,
                            current_digest,
                            f_bytes,
                            Some(r_bytes),
                        )?;
                        out.msg = new_cs;
                        out.commitment_digest = current_digest;
                        // Include any newly queued uncommitted updates in the replacement round.
                        out.updates.append(&mut ep.uncommitted_updates);
                        let sr = self.next_signing_round;
                        self.next_signing_round += 1;
                        resigned_nonces = Some(ResignedNonces {
                            funding: f_bytes,
                            revocation: r_bytes,
                            channel_id: ep.channel_id,
                            cs_num,
                            signing_round: sr,
                        });
                    }
                    Some(out.clone())
                } else {
                    None
                };
                ep.pending_outgoing_cs = Some(out);
                res
            } else {
                None
            };

            // If peer is still waiting for our RAA for an incoming CS we already accepted, replay RAA.
            let replay_ack = ep.last_incoming_cs.as_ref().and_then(|inc| {
                if inc.request.commitment_number == peer_msg.next_ack_number {
                    Some(inc.response.clone())
                } else {
                    None
                }
            });

            let replay_uncommitted = if replay_outgoing.is_none() {
                ep.uncommitted_updates.clone()
            } else {
                Vec::new()
            };

            let committed_received: Vec<TlcInfo> = ep
                .tlc_state
                .get_committed_received_tlcs()
                .cloned()
                .collect();
            ep.persist_snapshot();
            (
                (replay_outgoing, resigned_nonces),
                replay_ack,
                replay_uncommitted,
                committed_received,
            )
        };

        let (replay_outgoing, resigned_nonces) = replay_outgoing;
        if let Some(rn) = resigned_nonces {
            self.record_nonce_use(
                rn.funding,
                NonceBinding {
                    channel_id: rn.channel_id,
                    side,
                    commitment_number: rn.cs_num,
                    purpose: purpose_code(NoncePurposeV2::Commitment),
                    signing_round: rn.signing_round,
                },
            )?;
            self.record_nonce_use(
                rn.revocation,
                NonceBinding {
                    channel_id: rn.channel_id,
                    side,
                    commitment_number: rn.cs_num,
                    purpose: purpose_code(NoncePurposeV2::Revocation),
                    signing_round: rn.signing_round,
                },
            )?;
        }

        if let Some(ack_msg) = replay_ack {
            self.enqueue_message(ch_idx, side, WirePayload::RevokeAndAck { msg: ack_msg });
        }

        if let Some(out) = replay_outgoing {
            for upd in out.updates {
                let wire = match upd {
                    ReplayUpdate::Add(a) => FiberChannelMessage::AddTlc(a),
                    ReplayUpdate::Remove(r) => FiberChannelMessage::RemoveTlc(r),
                };
                self.enqueue_message(ch_idx, side, WirePayload::Channel(wire));
            }
            self.enqueue_message(
                ch_idx,
                side,
                WirePayload::CommitmentSigned {
                    msg: out.msg,
                    commitment_digest: out.commitment_digest,
                },
            );
        } else {
            for upd in replay_uncommitted {
                let wire = match upd {
                    ReplayUpdate::Add(a) => FiberChannelMessage::AddTlc(a),
                    ReplayUpdate::Remove(r) => FiberChannelMessage::RemoveTlc(r),
                };
                self.enqueue_message(ch_idx, side, WirePayload::Channel(wire));
            }
            self.maybe_send_commitment_signed(ch_idx, side)?;
        }

        // Re-check any committed received TLCs that may need forwarding or settlement after crash.
        for tlc in newly_committed_received {
            self.on_inbound_tlc_committed(ch_idx, side, tlc)?;
        }
        self.flush_retryable_removes(ch_idx, side)?;

        Ok(())
    }

    pub(crate) fn force_close_channel(
        &mut self,
        ch_idx: usize,
        initiating_side: usize,
    ) -> Result<()> {
        if self.channels[ch_idx].endpoints[0].is_closed()
            && self.channels[ch_idx].endpoints[1].is_closed()
        {
            return Ok(());
        }
        self.metrics.force_closes += 1;

        // Collect all known preimages from both endpoints (on-chain preimage revelation is public!).
        let mut onchain_preimages = BTreeMap::new();
        for side in 0..2 {
            for (&h, &p) in &self.channels[ch_idx].endpoints[side].known_preimages {
                onchain_preimages.insert(h, p);
            }
        }
        // Because upstream hops carry a strictly larger TLC expiry (`HOP_EXPIRY_DELTA`) than
        // downstream hops, if any downstream hop of a payment has already fulfilled or will
        // fulfill before timeout, the relay claims the upstream TLC on-chain with that preimage.
        for payment in self.payments.values() {
            let touches_ch = payment
                .legs
                .iter()
                .any(|l| l.channel_idx == ch_idx && l.tlc_id.is_some());
            if !touches_ch {
                continue;
            }
            let any_fulfilled = payment.preimage_revealed
                || payment
                    .legs
                    .iter()
                    .any(|l| l.status == SettlementStatus::Fulfilled);
            let will_fulfill = match payment.mpp_group_id {
                None => payment.target_outcome == TargetOutcome::Fulfill,
                Some(gid) => self
                    .mpp_groups
                    .get(&gid)
                    .is_some_and(|g| g.decided == Some(TargetOutcome::Fulfill)),
            };
            if any_fulfilled || will_fulfill {
                // Only claim on-chain if a downstream leg already revealed the preimage, OR
                // the final destination payee already holds the TLC (per HTLC expiry ordering,
                // the payee reveals the preimage before any upstream channel timelock expires).
                let has_received_or_downstream = any_fulfilled
                    || payment.legs.last().is_some_and(|last| {
                        last.tlc_id.is_some_and(|tid| {
                            self.channels[last.channel_idx].endpoints[1 - last.sender_side]
                                .tlc_state
                                .get(&TLCId::Received(tid))
                                .is_some()
                        })
                    });
                if has_received_or_downstream {
                    onchain_preimages.insert(payment.payment_hash, payment.preimage);
                }
            }
        }

        let preimage_vec: Vec<(Hash256, Hash256)> =
            onchain_preimages.iter().map(|(&h, &p)| (h, p)).collect();
        // Retract any undecided MPP group whose leg on this channel will time out without preimage.
        let mpp_to_retract: Vec<u64> = self
            .payments
            .values()
            .filter_map(|p| {
                let gid = p.mpp_group_id?;
                let touches = p
                    .legs
                    .iter()
                    .any(|l| l.channel_idx == ch_idx && l.tlc_id.is_some());
                if touches && !onchain_preimages.contains_key(&p.payment_hash) {
                    Some(gid)
                } else {
                    None
                }
            })
            .collect();
        for gid in mpp_to_retract {
            let undecided = self
                .mpp_groups
                .get(&gid)
                .is_some_and(|g| g.decided.is_none());
            if undecided {
                self.decide_mpp_group(gid, TargetOutcome::Fail)?;
            }
        }
        self.settle_channel_onchain(ch_idx, initiating_side, &onchain_preimages)?;
        self.enqueue_message(
            ch_idx,
            initiating_side,
            WirePayload::ForceCloseNotice {
                preimages: preimage_vec,
            },
        );
        Ok(())
    }

    fn handle_force_close_notice(
        &mut self,
        ch_idx: usize,
        side: usize,
        preimages: Vec<(Hash256, Hash256)>,
    ) -> Result<()> {
        let mut map: BTreeMap<Hash256, Hash256> = preimages.into_iter().collect();
        // Include any preimage revealed on-chain/downstream before this side observed the close.
        for (&h, &p) in &self.channels[ch_idx].endpoints[1 - side].known_preimages {
            map.insert(h, p);
        }
        for payment in self.payments.values() {
            if payment.preimage_revealed
                || payment
                    .legs
                    .iter()
                    .any(|l| l.status == SettlementStatus::Fulfilled)
            {
                map.insert(payment.payment_hash, payment.preimage);
            }
        }
        self.settle_channel_onchain(ch_idx, side, &map)
    }

    fn settle_channel_onchain(
        &mut self,
        ch_idx: usize,
        side: usize,
        onchain_preimages: &BTreeMap<Hash256, Hash256>,
    ) -> Result<()> {
        if self.channels[ch_idx].endpoints[side].is_closed() {
            return Ok(());
        }

        let settled_outbound: Vec<(u64, Hash256, RemoveTlcReason)> = {
            let ep = &mut self.channels[ch_idx].endpoints[side];
            ep.state = ChannelState::Closed(
                CloseFlags::UNCOOPERATIVE_LOCAL | CloseFlags::ONCHAIN_SETTLEMENT_CONFIRMED,
            );
            ep.reestablishing = false;
            ep.tlc_state.set_waiting_ack(false);
            ep.pending_outgoing_cs = None;
            ep.uncommitted_updates.clear();

            let mut out = Vec::new();
            let all_tlcs: Vec<TlcInfo> = ep.tlc_state.all_tlcs().cloned().collect();
            for tlc in all_tlcs {
                let reason = if let Some(&preimage) = onchain_preimages.get(&tlc.payment_hash) {
                    ep.known_preimages.insert(tlc.payment_hash, preimage);
                    if tlc.is_offered() {
                        ep.to_local_amount = ep
                            .to_local_amount
                            .checked_sub(tlc.amount)
                            .ok_or_else(|| anyhow::anyhow!("onchain local balance underflow"))?;
                        ep.to_remote_amount = ep
                            .to_remote_amount
                            .checked_add(tlc.amount)
                            .ok_or_else(|| anyhow::anyhow!("onchain remote balance overflow"))?;
                    } else {
                        ep.to_local_amount = ep
                            .to_local_amount
                            .checked_add(tlc.amount)
                            .ok_or_else(|| anyhow::anyhow!("onchain local balance overflow"))?;
                        ep.to_remote_amount = ep
                            .to_remote_amount
                            .checked_sub(tlc.amount)
                            .ok_or_else(|| anyhow::anyhow!("onchain remote balance underflow"))?;
                    }
                    RemoveTlcReason::RemoveTlcFulfill(RemoveTlcFulfill {
                        payment_preimage: preimage,
                    })
                } else {
                    make_fail_reason(TlcErrorCode::TemporaryChannelFailure)
                };
                if tlc.is_offered() {
                    out.push((tlc.id(), tlc.payment_hash, reason));
                }
                ep.tlc_state.apply_remove_tlc(tlc.tlc_id);
            }
            ep.persist_snapshot();
            out
        };

        for (tlc_id, payment_hash, reason) in settled_outbound {
            match &reason {
                RemoveTlcReason::RemoveTlcFulfill(_) => self.metrics.tlcs_fulfilled += 1,
                RemoveTlcReason::RemoveTlcFail(_) => self.metrics.tlcs_failed += 1,
            }
            self.on_outbound_tlc_settled(ch_idx, side, tlc_id, payment_hash, reason)?;
        }
        Ok(())
    }

    fn compute_state_digest(&self) -> String {
        let mut buf = Vec::with_capacity(512);
        buf.extend_from_slice(&self.tick.to_le_bytes());
        buf.extend_from_slice(&(self.channels.len() as u64).to_le_bytes());
        for ch in &self.channels {
            buf.extend_from_slice(ch.channel_id.as_ref());
            for ep in &ch.endpoints {
                buf.extend_from_slice(&ep.to_local_amount.to_le_bytes());
                buf.extend_from_slice(&ep.to_remote_amount.to_le_bytes());
                buf.extend_from_slice(&ep.commitment_numbers.get_local().to_le_bytes());
                buf.extend_from_slice(&ep.commitment_numbers.get_remote().to_le_bytes());
                buf.extend_from_slice(&ep.tlc_state.get_next_offering().to_le_bytes());
                buf.extend_from_slice(&ep.tlc_state.get_next_received().to_le_bytes());
                buf.push(u8::from(ep.is_closed()));
                buf.extend_from_slice(&ep.own_nonce.public_nonce.serialize());
            }
        }
        buf.extend_from_slice(&(self.nonce_ledger.len() as u64).to_le_bytes());
        hash_fuzz_state(FUZZER_NAME, &buf)
    }

    fn into_report(self, seed: u64, steps: usize) -> FuzzReport {
        let state_digest = self.compute_state_digest();
        let mut metrics = BTreeMap::new();
        metrics.insert("steps_executed".to_owned(), self.metrics.steps_executed);
        metrics.insert("tlcs_added".to_owned(), self.metrics.tlcs_added);
        metrics.insert("tlcs_fulfilled".to_owned(), self.metrics.tlcs_fulfilled);
        metrics.insert("tlcs_failed".to_owned(), self.metrics.tlcs_failed);
        metrics.insert(
            "commitments_signed".to_owned(),
            self.metrics.commitments_signed,
        );
        metrics.insert("revokes_acked".to_owned(), self.metrics.revokes_acked);
        metrics.insert(
            "reestablishes_sent".to_owned(),
            self.metrics.reestablishes_sent,
        );
        metrics.insert("node_crashes".to_owned(), self.metrics.node_crashes);
        metrics.insert("force_closes".to_owned(), self.metrics.force_closes);
        metrics.insert("packets_dropped".to_owned(), self.metrics.packets_dropped);
        metrics.insert(
            "packets_duplicated".to_owned(),
            self.metrics.packets_duplicated,
        );
        metrics.insert(
            "packets_reordered".to_owned(),
            self.metrics.packets_reordered,
        );
        metrics.insert("relays_started".to_owned(), self.metrics.relays_started);
        metrics.insert(
            "mpp_splits_started".to_owned(),
            self.metrics.mpp_splits_started,
        );
        metrics.insert(
            "unique_nonces_tracked".to_owned(),
            self.nonce_ledger.len() as u64,
        );

        FuzzReport {
            fuzzer: FUZZER_NAME,
            seed,
            steps,
            state_digest,
            invariants_checked: self.metrics.invariants_checked,
            metrics,
        }
    }
}

fn purpose_code(purpose: NoncePurposeV2) -> u8 {
    match purpose {
        NoncePurposeV2::Commitment => 0,
        NoncePurposeV2::Revocation => 1,
        NoncePurposeV2::Closing => 2,
        NoncePurposeV2::ChannelAnnouncement => 3,
    }
}

fn derive_privkey(prng: &mut SimPrng, node_idx: usize) -> Privkey {
    let mut bytes = prng.random_array::<32>();
    bytes[0] = (node_idx as u8).wrapping_add(1);
    bytes[31] |= 1;
    Privkey::from_slice(&bytes)
}

fn derive_nonce_seed(
    channel_id: Hash256,
    node_idx: usize,
    crash_epoch: u64,
    nonce_seq: u64,
    number: u64,
    purpose: NoncePurposeV2,
) -> [u8; 32] {
    let mut hasher = ckb_hash::new_blake2b();
    hasher.update(b"fiber-dst-v2-nonce-seed:");
    hasher.update(channel_id.as_ref());
    hasher.update(&(node_idx as u64).to_le_bytes());
    hasher.update(&crash_epoch.to_le_bytes());
    hasher.update(&nonce_seq.to_le_bytes());
    hasher.update(&number.to_le_bytes());
    hasher.update(&[purpose_code(purpose)]);
    let mut out = [0u8; 32];
    hasher.finalize(&mut out);
    out
}

fn make_fail_reason(code: TlcErrorCode) -> RemoveTlcReason {
    RemoveTlcReason::RemoveTlcFail(TlcErrPacket::new(TlcErr::new(code), &[0u8; 32]))
}

/// Ensures a 32-byte digest is a valid non-zero secp256k1 scalar for `PartialSignature` encoding.
fn normalize_scalar_bytes(mut bytes: [u8; 32]) -> [u8; 32] {
    // Clearing the top byte guarantees `< secp256k1::curve::ORDER`, and setting bit 0 guarantees `!= 0`.
    bytes[0] = 0;
    bytes[31] |= 1;
    bytes
}

fn pack_pub_nonce(bytes: [u8; 66]) -> molecule_fiber::PubNonce {
    molecule_fiber::PubNonce::from_slice(&bytes).expect("66-byte pubnonce")
}

fn build_commitment_signed_v2(
    channel_id: Hash256,
    commitment_number: u64,
    digest: [u8; 32],
    funding_nonce: [u8; 66],
    revocation_nonce: Option<[u8; 66]>,
) -> Result<CommitmentSignedV2> {
    let sig_bytes = normalize_scalar_bytes(digest);
    let rev_opt = match revocation_nonce {
        Some(n) => molecule_fiber::PubNonceOpt::new_builder()
            .set(Some(pack_pub_nonce(n)))
            .build(),
        None => molecule_fiber::PubNonceOpt::default(),
    };
    let packed = molecule_fiber::CommitmentSignedV2::new_builder()
        .channel_id(channel_id.into())
        .commitment_number(commitment_number.pack())
        .funding_tx_partial_signature(sig_bytes.pack())
        .funding_nonce(pack_pub_nonce(funding_nonce))
        .revocation_nonce(rev_opt)
        .build();
    CommitmentSignedV2::try_from(packed)
        .map_err(|e| anyhow::anyhow!("build CommitmentSignedV2: {e}"))
}

fn build_revoke_and_ack_v2(
    channel_id: Hash256,
    commitment_number: u64,
    digest: [u8; 32],
    revocation_nonce: [u8; 66],
    next_per_commitment_point: Pubkey,
    next_commitment_nonce: [u8; 66],
) -> Result<RevokeAndAckV2> {
    let sig_bytes = normalize_scalar_bytes(digest);
    let packed = molecule_fiber::RevokeAndAckV2::new_builder()
        .channel_id(channel_id.into())
        .commitment_number(commitment_number.pack())
        .revocation_partial_signature(sig_bytes.pack())
        .revocation_nonce(pack_pub_nonce(revocation_nonce))
        .next_per_commitment_point(next_per_commitment_point.into())
        .next_commitment_nonce(pack_pub_nonce(next_commitment_nonce))
        .build();
    RevokeAndAckV2::try_from(packed).map_err(|e| anyhow::anyhow!("build RevokeAndAckV2: {e}"))
}
