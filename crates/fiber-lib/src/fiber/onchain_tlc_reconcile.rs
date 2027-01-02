//! On-chain identity invariant: a V2 settlement witness exposes the full payment hash
//! and an unlock index. The watchtower must resolve that index against the immutable
//! settlement snapshot committed by the force-closed commitment transaction before persisting
//! a settlement proof for an exact local TLC id and full 32-byte payment hash.

use ckb_hash::blake2b_256;
use ckb_sdk::util::blake160;
use ckb_types::{core::EpochNumberWithFraction, packed::Script};
use fiber_types::watchtower::settlement_data_witness;
use fiber_types::{
    AppliedFlags, ChannelData, ChannelFeatures, ChannelState, CloseFlags, Hash256, HashAlgorithm,
    InboundTlcStatus, OutboundTlcStatus, Pubkey, RemoveTlcFulfill, RemoveTlcReason, SettlementData,
    TLCId, TlcErr, TlcErrPacket, TlcErrorCode, TlcInfo,
};
use musig2::{secp::Point, KeyAggContext};
use serde::{Deserialize, Serialize};
use tracing::{error, warn};

use crate::fiber::channel::{
    settlement_tlc_to_witness, tlc_expiry_delay, ChannelActorState, ChannelActorStateStore,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrackedSettlementTlc {
    pub tlc_id: TLCId,
    pub payment_hash: Hash256,
    pub hash_algorithm: HashAlgorithm,
    pub witness: Vec<u8>,
    pub channel_features: ChannelFeatures,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedCommitmentLock {
    pub for_remote: bool,
    pub commitment_number: u64,
    pub witness_hash: [u8; 20],
}

/// Validate the script and funding keys, then extract the commitment direction, number and witness hash.
pub fn parse_commitment_lock(
    commitment_lock: &Script,
    local_funding: &Pubkey,
    remote_funding: &Pubkey,
) -> Option<ParsedCommitmentLock> {
    let expected_commitment_lock = crate::ckb::contracts::get_script_by_contract(
        crate::ckb::contracts::Contract::CommitmentLock,
        &[],
    );
    if commitment_lock.code_hash() != expected_commitment_lock.code_hash()
        || commitment_lock.hash_type() != expected_commitment_lock.hash_type()
    {
        return None;
    }
    let lock_args = commitment_lock.args().raw_data();
    if lock_args.len() != 58 || lock_args[57] != ChannelFeatures::V2.bits() {
        return None;
    }
    let pubkey_hash = &lock_args[0..20];

    // Aggregated pubkey for remote commitment: [local_funding, remote_funding]
    let remote_ctx = KeyAggContext::new([*local_funding, *remote_funding]).ok()?;
    let remote_xonly = remote_ctx.aggregated_pubkey::<Point>().serialize_xonly();
    let expected_remote_pubkey_hash = &blake2b_256(remote_xonly)[0..20];

    // Aggregated pubkey for local commitment: [remote_funding, local_funding]
    let local_ctx = KeyAggContext::new([*remote_funding, *local_funding]).ok()?;
    let local_xonly = local_ctx.aggregated_pubkey::<Point>().serialize_xonly();
    let expected_local_pubkey_hash = &blake2b_256(local_xonly)[0..20];

    let for_remote = if pubkey_hash == expected_remote_pubkey_hash {
        true
    } else if pubkey_hash == expected_local_pubkey_hash {
        false
    } else {
        return None;
    };

    let commitment_number = u64::from_be_bytes(lock_args[28..36].try_into().ok()?);
    let witness_hash: [u8; 20] = lock_args[36..56].try_into().ok()?;

    Some(ParsedCommitmentLock {
        for_remote,
        commitment_number,
        witness_hash,
    })
}

/// Select a candidate local, preceding remote or pending remote snapshot without verifying its hash.
pub fn settlement_data_for_commitment(
    channel_data: &ChannelData,
    for_remote: bool,
    commitment_number: u64,
) -> &SettlementData {
    if for_remote {
        if channel_data
            .revocation_data
            .as_ref()
            .and_then(|revocation| {
                commitment_number
                    .checked_sub(1)
                    .map(|previous| revocation.commitment_number == previous)
            })
            .unwrap_or(false)
        {
            &channel_data.remote_settlement_data
        } else {
            &channel_data.pending_remote_settlement_data
        }
    } else {
        &channel_data.local_settlement_data
    }
}

/// Wrap the candidate snapshot in Some; this adds no validation and currently has no callers.
#[allow(dead_code)]
pub fn select_commitment_settlement_data(
    channel_data: &ChannelData,
    for_remote: bool,
    commitment_number: u64,
) -> Option<&SettlementData> {
    Some(settlement_data_for_commitment(
        channel_data,
        for_remote,
        commitment_number,
    ))
}

/// Accept a candidate snapshot only when its witness hash matches the on-chain commitment lock.
pub fn verify_and_select_settlement_data<'a>(
    channel_data: &'a ChannelData,
    commitment_lock: &Script,
) -> Option<(bool, u64, &'a SettlementData)> {
    verify_and_select_settlement_data_with_superseded(channel_data, &[], commitment_lock)
}

/// Like [`verify_and_select_settlement_data`], also accepting superseded same-number
/// remote snapshots kept outside [`ChannelData`].
pub fn verify_and_select_settlement_data_with_superseded<'a>(
    channel_data: &'a ChannelData,
    superseded: &'a [SettlementData],
    commitment_lock: &Script,
) -> Option<(bool, u64, &'a SettlementData)> {
    let parsed = parse_commitment_lock(
        commitment_lock,
        &channel_data.local_funding_pubkey,
        &channel_data.remote_funding_pubkey,
    )?;
    // Before the first RAA there is no revocation number to distinguish the initial
    // remote commitment from a newer pending one. Bind candidates to the lock hash
    // instead of treating the commitment-number heuristic as authoritative.
    let remote_candidates: Vec<&SettlementData> =
        std::iter::once(&channel_data.remote_settlement_data)
            .chain(std::iter::once(
                &channel_data.pending_remote_settlement_data,
            ))
            .chain(superseded.iter())
            .collect();
    let local_candidates = [&channel_data.local_settlement_data];
    let candidates: &[&SettlementData] = if parsed.for_remote {
        &remote_candidates
    } else {
        &local_candidates
    };
    for &settlement_data in candidates {
        // A bad persisted candidate must not abort the shared watchtower scan,
        // nor hide a later valid pending/superseded snapshot for this channel.
        let settlement_witness = match settlement_data_witness(
            settlement_data,
            parsed.for_remote,
            channel_data.local_settlement_pubkey(),
            channel_data.remote_settlement_key,
        ) {
            Ok(witness) => witness,
            Err(error) => {
                warn!(channel_id = %channel_data.channel_id, %error, "Skipping invalid settlement snapshot");
                continue;
            }
        };
        if blake160(&settlement_witness).as_ref() == parsed.witness_hash {
            return Some((parsed.for_remote, parsed.commitment_number, settlement_data));
        }
    }
    warn!(
        "Settlement snapshot hash does not match commitment lock for channel {:?}, commitment {}",
        channel_data.channel_id, parsed.commitment_number
    );
    None
}

/// Recover the TLC reconciliation scope for a shutdown transaction.
/// Revoked remote commitments are resolved by revocation rather than individual TLC claims.
/// Represent their scope as empty; this is not a witness snapshot and must never be used by
/// the watchtower to decode settlement witnesses. Completion still requires the chain signal
/// that all commitment cells have been spent.
pub(crate) fn recover_shutdown_settlement_data_with_superseded(
    channel_data: &ChannelData,
    superseded: &[SettlementData],
    commitment_lock: &Script,
) -> Option<(bool, u64, SettlementData)> {
    let parsed = parse_commitment_lock(
        commitment_lock,
        &channel_data.local_funding_pubkey,
        &channel_data.remote_funding_pubkey,
    )?;
    if parsed.for_remote
        && channel_data
            .revocation_data
            .as_ref()
            .is_some_and(|revocation| parsed.commitment_number <= revocation.commitment_number)
    {
        return Some((
            true,
            parsed.commitment_number,
            SettlementData {
                local_amount: 0,
                remote_amount: 0,
                tlcs: vec![],
            },
        ));
    }
    verify_and_select_settlement_data_with_superseded(channel_data, superseded, commitment_lock)
        .map(|(for_remote, number, data)| (for_remote, number, data.clone()))
}

/// Recover an empty settlement scope for a revoked local commitment that was broadcast on chain.
/// A revoked local commitment has no retained historical snapshot and can only be penalty-swept by
/// the remote peer; mirroring the revoked-remote fallback lets settlement completion clear
/// `WAITING_ONCHAIN_SETTLEMENT`.
pub(crate) fn recover_revoked_local_commitment_settlement(
    state: &ChannelActorState,
    channel_data: &ChannelData,
    commitment_lock: &Script,
) -> Option<(bool, u64, SettlementData)> {
    let parsed = parse_commitment_lock(
        commitment_lock,
        &channel_data.local_funding_pubkey,
        &channel_data.remote_funding_pubkey,
    )?;
    let latest_accepted_revoked_predecessor = state
        .session
        .incoming
        .as_ref()
        .filter(|incoming| incoming.response.is_some())
        .map(|incoming| incoming.funding.number);
    (!parsed.for_remote
        && latest_accepted_revoked_predecessor
            .is_some_and(|latest| parsed.commitment_number < latest))
    .then_some((
        false,
        parsed.commitment_number,
        SettlementData {
            local_amount: 0,
            remote_amount: 0,
            tlcs: vec![],
        },
    ))
}

/// Apply an on-chain-confirmed fulfillment to a received TLC in `state`, setting `removed_reason`
/// and `AppliedFlags::REMOVE`. Returns whether `state` was modified.
pub(crate) fn apply_onchain_fulfilled_received_tlc(
    state: &mut ChannelActorState,
    id: u64,
    fulfill: RemoveTlcReason,
) -> bool {
    let tlc_id = TLCId::Received(id);
    let mut changed = false;
    if state
        .tlc_state
        .get(&tlc_id)
        .is_some_and(|existing| existing.removed_reason.is_none())
    {
        state.tlc_state.set_received_tlc_removed(id, fulfill);
        changed = true;
    } else if let Some(existing) = state.tlc_state.get_mut(&tlc_id) {
        if existing.removed_reason.as_ref() != Some(&fulfill) {
            existing.removed_reason = Some(fulfill);
            changed = true;
        }
    }
    if let Some(existing) = state.tlc_state.get_mut(&tlc_id) {
        if !existing.applied_flags.contains(AppliedFlags::REMOVE) {
            existing.applied_flags.insert(AppliedFlags::REMOVE);
            changed = true;
        }
    }
    changed
}

/// Apply an on-chain timeout settlement to a received TLC in `state`, overwriting any unconfirmed
/// local `RemoveTlcFulfill` with `ExpiryTooSoon` and setting `AppliedFlags::REMOVE`.
/// Returns the TLC's `payment_hash` if the TLC exists in `state`.
pub(crate) fn apply_onchain_timed_out_received_tlc(
    state: &mut ChannelActorState,
    id: u64,
) -> Option<Hash256> {
    let tlc_id = TLCId::Received(id);
    let timeout_reason = RemoveTlcReason::RemoveTlcFail(TlcErrPacket::new(
        TlcErr::new(TlcErrorCode::ExpiryTooSoon),
        &fiber_types::NO_SHARED_SECRET,
    ));
    let payment_hash = if state
        .tlc_state
        .get(&tlc_id)
        .is_some_and(|existing| existing.removed_reason.is_none())
    {
        state.tlc_state.set_received_tlc_removed(id, timeout_reason)
    } else if let Some(existing) = state.tlc_state.get_mut(&tlc_id) {
        if matches!(
            existing.removed_reason,
            Some(RemoveTlcReason::RemoveTlcFulfill(_))
        ) {
            existing.removed_reason = Some(timeout_reason);
        }
        existing.payment_hash
    } else {
        return None;
    };
    if let Some(existing) = state.tlc_state.get_mut(&tlc_id) {
        existing.applied_flags.insert(AppliedFlags::REMOVE);
    }
    Some(payment_hash)
}

/// Extract TLC identities and witnesses from a verified snapshot for Watchtower scanning,
/// converting TLC IDs to the local channel's direction.
#[allow(dead_code)]
pub fn tracked_settlement_tlcs(
    settlement_data: &SettlementData,
    for_remote: bool,
    channel_features: ChannelFeatures,
) -> Vec<TrackedSettlementTlc> {
    settlement_data
        .tlcs
        .iter()
        .map(|tlc| TrackedSettlementTlc {
            tlc_id: if for_remote {
                tlc.tlc_id
            } else {
                tlc.tlc_id.flip()
            },
            payment_hash: tlc.payment_hash,
            hash_algorithm: tlc.hash_algorithm,
            witness: settlement_tlc_to_witness(tlc, for_remote),
            channel_features,
        })
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnChainTlcSettlement {
    /// The full payment hash from the commitment's immutable settlement snapshot.
    pub payment_hash: Hash256,
    /// The hash algorithm committed for this TLC.
    pub hash_algorithm: HashAlgorithm,
    /// Preimage revealed by the settlement witness, when the TLC was claimed with one.
    pub preimage: Option<Hash256>,
    /// The settlement transaction that consumed this TLC's output.
    pub tx_hash: Hash256,
    /// The pending-HTLC index inside that settlement witness.
    pub tlc_index: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OnChainTlcResolution {
    Unknown,
    Fulfilled(Hash256),
    SettledWithoutPreimage,
    /// The output was consumed with a preimage that does not match the full payment hash.
    SettledWithInvalidPreimage,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct OnChainFulfilledTlc {
    pub upstream_tlc_key: Option<crate::fiber_types::UpstreamTlcKey>,
    pub tlc_id: TLCId,
    pub forwarding_tlc: Option<(Hash256, u64)>,
    pub payment_hash: Hash256,
    pub attempt_id: Option<u64>,
    pub preimage: Hash256,
}

/// An origin-payer TLC already marked removed off-chain whose preimage is independently
/// confirmed by this channel's on-chain settlement record.
///
/// Such a TLC may already be `RemoteRemoved`, while the corresponding payment attempt is still
/// inflight because the remove commitment handshake never reached `apply_remove_tlc_operation`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct OnChainConfirmedPayerTlc {
    pub upstream_tlc_key: Option<crate::fiber_types::UpstreamTlcKey>,
    pub tlc_id: TLCId,
    pub payment_hash: Hash256,
    pub attempt_id: u64,
    pub preimage: Hash256,
}

impl OnChainFulfilledTlc {
    pub(crate) fn session_key(&self) -> crate::fiber_types::PaymentSessionKey {
        crate::fiber_types::PaymentSessionKey {
            payment_hash: self.payment_hash,
            upstream_tlc_key: self.upstream_tlc_key,
        }
    }
}

impl OnChainConfirmedPayerTlc {
    pub(crate) fn session_key(&self) -> crate::fiber_types::PaymentSessionKey {
        crate::fiber_types::PaymentSessionKey {
            payment_hash: self.payment_hash,
            upstream_tlc_key: self.upstream_tlc_key,
        }
    }
}

/// An offered TLC failed by an on-chain timeout or exclusion from a confirmed commitment.
#[derive(Debug, Clone)]
pub(crate) struct OnChainTimeoutSettledTlc {
    pub upstream_tlc_key: Option<crate::fiber_types::UpstreamTlcKey>,
    /// The downstream TLC on the force-closed channel that must be marked removed locally.
    pub tlc_id: TLCId,
    pub payment_hash: Hash256,
    pub shared_secret: [u8; 32],
    /// Exact peer error packet when the excluded TLC already received `RemoveTlcFail` before
    /// force-close, so downstream terminal failures like `InvoiceCancelled` are preserved instead
    /// of being overwritten with a synthetic channel failure.
    pub recorded_fail: Option<TlcErrPacket>,
    pub role: OnChainTimeoutTlcRole,
}

impl OnChainTimeoutSettledTlc {
    pub(crate) fn session_key(&self) -> crate::fiber_types::PaymentSessionKey {
        crate::fiber_types::PaymentSessionKey {
            payment_hash: self.payment_hash,
            upstream_tlc_key: self.upstream_tlc_key,
        }
    }

    /// Build the upstream or local `RemoveTlcReason` for this on-chain failed TLC.
    ///
    /// For a forwarded TLC that already recorded a downstream `RemoveTlcFail` packet before
    /// force-close, wrap it with this hop's shared secret via [`TlcErrPacket::backward`] so
    /// upstream nodes and the origin payer peel every onion layer identically to normal
    /// forwarding. If wrapping fails (for example, if a peer sent a non-forwardable plaintext
    /// error packet), fall back to a fresh error packet originated at this hop.
    pub(crate) fn remove_reason(&self, fallback_error_code: TlcErrorCode) -> RemoveTlcReason {
        let packet = match (&self.role, &self.recorded_fail) {
            (OnChainTimeoutTlcRole::Forwarded { .. }, Some(packet)) => packet
                .clone()
                .backward(&self.shared_secret)
                .unwrap_or_else(|err| {
                    warn!(
                        "Failed to wrap recorded downstream fail packet for forwarded TLC {:?} ({}): {:?}; falling back to {:?}",
                        self.tlc_id, self.payment_hash, err, fallback_error_code
                    );
                    TlcErrPacket::new(TlcErr::new(fallback_error_code), &self.shared_secret)
                }),
            (OnChainTimeoutTlcRole::OriginPayer { .. }, Some(packet)) => packet.clone(),
            (_, None) => TlcErrPacket::new(TlcErr::new(fallback_error_code), &self.shared_secret),
        };
        RemoveTlcReason::RemoveTlcFail(packet)
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct OnChainReceivedTimeoutSettledTlc {
    pub tlc_id: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OnChainTimeoutTlcRole {
    /// This node forwarded the TLC: fail the upstream received TLC.
    Forwarded {
        forwarding_channel_id: Hash256,
        forwarding_tlc_id: u64,
    },
    /// This node is the origin payer: notify the payment session of final failure.
    OriginPayer { attempt_id: Option<u64> },
}

pub(crate) fn resolve_onchain_tlc(
    channel_id: &Hash256,
    store: &impl ChannelActorStateStore,
    tlc_id: TLCId,
    payment_hash: Hash256,
    hash_algorithm: HashAlgorithm,
) -> OnChainTlcResolution {
    let Some(settlement) = store.get_onchain_tlc_settlement(channel_id, tlc_id, &payment_hash)
    else {
        return OnChainTlcResolution::Unknown;
    };

    if settlement.payment_hash != payment_hash || settlement.hash_algorithm != hash_algorithm {
        warn!(
            "Ignoring mismatched on-chain settlement identity for channel {:?} tlc {:?} tx {:?}: stored hash {:?}/{:?}, expected {:?}/{:?}",
            channel_id,
            tlc_id,
            settlement.tx_hash,
            settlement.payment_hash,
            settlement.hash_algorithm,
            payment_hash,
            hash_algorithm
        );
        return OnChainTlcResolution::Unknown;
    }
    let Some(preimage) = settlement.preimage else {
        return OnChainTlcResolution::SettledWithoutPreimage;
    };
    let discovered_payment_hash: Hash256 = hash_algorithm.hash(preimage).into();
    if discovered_payment_hash == payment_hash {
        return OnChainTlcResolution::Fulfilled(preimage);
    }
    error!(
        "On-chain preimage for channel {:?} tlc {:?} tx {:?} hashes to {:?}, expected full hash {:?}: treat as failed settlement",
        channel_id, tlc_id, settlement.tx_hash, discovered_payment_hash, payment_hash
    );
    OnChainTlcResolution::SettledWithInvalidPreimage
}

pub(crate) fn onchain_fulfilled_preimage(
    channel_id: &Hash256,
    store: &impl ChannelActorStateStore,
    tlc: &TlcInfo,
) -> Option<Hash256> {
    match resolve_onchain_tlc(
        channel_id,
        store,
        tlc.tlc_id,
        tlc.payment_hash,
        tlc.hash_algorithm,
    ) {
        OnChainTlcResolution::Fulfilled(preimage) => Some(preimage),
        OnChainTlcResolution::Unknown
        | OnChainTlcResolution::SettledWithoutPreimage
        | OnChainTlcResolution::SettledWithInvalidPreimage => None,
    }
}

/// Returns whether a received TLC with a local `RemoveTlcFulfill` is durably confirmed
/// fulfilled on-chain: either via an exact on-chain preimage proof, or (only when on-chain
/// resolution is `Unknown`) via `AppliedFlags::REMOVE` backed by a canonical confirmed
/// `ShutdownSettlementRecord` that excludes the TLC. Explicitly rejects
/// `SettledWithoutPreimage`, `SettledWithInvalidPreimage`, and mismatched on-chain preimages.
pub(crate) fn is_onchain_confirmed_fulfilled_received_tlc(
    state: &ChannelActorState,
    store: &impl ChannelActorStateStore,
    tlc: &TlcInfo,
) -> bool {
    let Some(RemoveTlcReason::RemoveTlcFulfill(fulfill)) = &tlc.removed_reason else {
        return false;
    };
    let channel_id = state.get_id();
    match resolve_onchain_tlc(
        &channel_id,
        store,
        tlc.tlc_id,
        tlc.payment_hash,
        tlc.hash_algorithm,
    ) {
        OnChainTlcResolution::Fulfilled(preimage) => {
            if preimage != fulfill.payment_preimage {
                warn!(
                    "Skipping already-fulfilled TLC {:?} in channel {:?}: local preimage does not match on-chain preimage",
                    tlc.tlc_id, channel_id
                );
                false
            } else {
                true
            }
        }
        OnChainTlcResolution::SettledWithoutPreimage
        | OnChainTlcResolution::SettledWithInvalidPreimage => false,
        OnChainTlcResolution::Unknown => {
            tlc.applied_flags.contains(AppliedFlags::REMOVE)
                && Hash256::from(tlc.hash_algorithm.hash(fulfill.payment_preimage))
                    == tlc.payment_hash
                && state
                    .load_shutdown_settlement_record(store)
                    .is_some_and(|record| !settlement_record_includes_tlc(&record, tlc.tlc_id))
        }
    }
}

pub(crate) fn collect_onchain_fulfilled_tlcs(
    state: &ChannelActorState,
    store: &impl ChannelActorStateStore,
) -> Vec<OnChainFulfilledTlc> {
    let channel_id = state.get_id();
    state
        .tlc_state
        .all_tlcs()
        .filter(|tlc| can_reconcile_onchain_fulfillment(tlc))
        .filter_map(|tlc| {
            let OnChainTlcResolution::Fulfilled(preimage) = resolve_onchain_tlc(
                &channel_id,
                store,
                tlc.tlc_id,
                tlc.payment_hash,
                tlc.hash_algorithm,
            ) else {
                return None;
            };
            Some(OnChainFulfilledTlc {
                upstream_tlc_key: tlc.upstream_tlc_key,
                tlc_id: tlc.tlc_id,
                forwarding_tlc: tlc.forwarding_tlc,
                payment_hash: tlc.payment_hash,
                attempt_id: tlc.attempt_id,
                preimage,
            })
        })
        .collect()
}

/// Collect already-removed first-hop TLCs that still need their payer-side attempt outcome
/// reconciled. The `attempt_id` is local metadata persisted on the offered TLC; forwarded TLCs do
/// not carry one and are deliberately excluded.
pub(crate) fn collect_onchain_confirmed_payer_tlcs(
    state: &ChannelActorState,
    store: &impl ChannelActorStateStore,
) -> Vec<OnChainConfirmedPayerTlc> {
    let channel_id = state.get_id();
    state
        .tlc_state
        .offered_tlcs
        .tlcs
        .iter()
        .filter(|tlc| tlc.forwarding_tlc.is_none())
        .filter_map(|tlc| {
            let attempt_id = tlc.attempt_id?;
            let reason = tlc.removed_reason.as_ref()?;
            if !matches!(reason, RemoveTlcReason::RemoveTlcFulfill(_))
                && !is_uncommitted_payer_failure(tlc)
            {
                return None;
            }
            let preimage = onchain_fulfilled_preimage(&channel_id, store, tlc)?;
            if matches!(reason, RemoveTlcReason::RemoveTlcFulfill(fulfill) if preimage != fulfill.payment_preimage) {
                warn!(
                    "Skipping payer TLC {:?} in channel {:?}: local fulfill preimage does not match on-chain preimage",
                    tlc.tlc_id, channel_id
                );
                return None;
            }
            Some(OnChainConfirmedPayerTlc {
                upstream_tlc_key: tlc.upstream_tlc_key,
                tlc_id: tlc.tlc_id,
                payment_hash: tlc.payment_hash,
                attempt_id,
                preimage,
            })
        })
        .collect()
}

fn is_uncommitted_payer_failure(tlc: &TlcInfo) -> bool {
    tlc.is_offered()
        && tlc.forwarding_tlc.is_none()
        && tlc.attempt_id.is_some()
        && matches!(tlc.removed_reason, Some(RemoveTlcReason::RemoveTlcFail(_)))
        && tlc.removed_confirmed_at.is_none()
        && !tlc.applied_flags.contains(AppliedFlags::REMOVE)
}

/// Release an origin-payer TLC only after its on-chain fulfillment was acknowledged.
/// Also replaces an uncommitted peer failure when the chain proves fulfillment.
pub(crate) fn confirm_onchain_payer_fulfill(
    state: &mut ChannelActorState,
    fulfilled: OnChainConfirmedPayerTlc,
) -> bool {
    let Some(tlc) = state.tlc_state.get_mut(&fulfilled.tlc_id) else {
        return false;
    };
    if !tlc.is_offered()
        || tlc.forwarding_tlc.is_some()
        || tlc.payment_hash != fulfilled.payment_hash
        || tlc.attempt_id != Some(fulfilled.attempt_id)
        || tlc.applied_flags.contains(AppliedFlags::REMOVE)
        || Hash256::from(tlc.hash_algorithm.hash(fulfilled.preimage)) != tlc.payment_hash
        || !(is_uncommitted_payer_failure(tlc)
            || matches!(&tlc.removed_reason,
                Some(RemoveTlcReason::RemoveTlcFulfill(reason))
                    if reason.payment_preimage == fulfilled.preimage))
    {
        return false;
    }
    tlc.removed_reason = Some(RemoveTlcReason::RemoveTlcFulfill(RemoveTlcFulfill {
        payment_preimage: fulfilled.preimage,
    }));
    tlc.applied_flags.insert(AppliedFlags::REMOVE);
    true
}

fn verified_non_revoked_shutdown_record(
    state: &ChannelActorState,
    store: &impl ChannelActorStateStore,
) -> Option<fiber_types::ShutdownSettlementRecord> {
    // This state is entered only after the force-close transaction is confirmed.
    // Together with its verified snapshot it proves exclusion, independently of
    // whether the peer has withdrawn its remaining commitment balance cells.
    if !state.is_waiting_onchain_settlement() {
        return None;
    }
    // A missing or mismatched shutdown snapshot cannot prove exclusion.
    let record = state.load_shutdown_settlement_record(store)?;
    // Zero amounts AND empty TLC list identify the synthetic revocation scope, not a real snapshot.
    // A verified UDT commitment can have both balances locked in listed TLCs (0/0) with non-empty `tlcs`.
    if (record.settlement_data.local_amount == 0
        && record.settlement_data.remote_amount == 0
        && record.settlement_data.tlcs.is_empty())
        // Revocation data describes the peer's commitments, never our local commitment.
        || (record.for_remote && store
            .get_local_watch_channel(&state.get_id())
            .is_some_and(|data| {
                data.revocation_data.is_some_and(|revocation| {
                    record.commitment_number <= revocation.commitment_number
                })
            }))
    {
        return None;
    }
    Some(record)
}

fn settlement_record_includes_tlc(
    record: &fiber_types::ShutdownSettlementRecord,
    tlc_id: TLCId,
) -> bool {
    record.settlement_data.tlcs.iter().any(|included| {
        let local_id = if record.for_remote {
            included.tlc_id
        } else {
            included.tlc_id.flip()
        };
        local_id == tlc_id
    })
}

fn has_pending_remove_effect(state: &ChannelActorState, tlc: &TlcInfo) -> bool {
    state
        .session
        .remove_effects
        .iter()
        .any(|(effect, _)| effect.tlc_id == tlc.tlc_id && effect.payment_hash == tlc.payment_hash)
}

/// Offered updates excluded by a confirmed force close can no longer be paid on this channel.
/// A missing snapshot or the synthetic zero-valued revocation scope is not exclusion evidence.
pub(crate) fn collect_onchain_excluded_tlcs(
    state: &ChannelActorState,
    store: &impl ChannelActorStateStore,
) -> Vec<OnChainTimeoutSettledTlc> {
    let Some(record) = verified_non_revoked_shutdown_record(state, store) else {
        return vec![];
    };
    state
        .tlc_state
        .offered_tlcs
        .tlcs
        .iter()
        .filter(|tlc| {
            // An already-applied removal or one already queued in `remove_effects` has no
            // remaining effects to reconcile here. A crash between setting `removed_confirmed_at`
            // and populating `remove_effects` leaves `AppliedFlags::REMOVE` clear and the outbox
            // empty, so it must still be delivered before finalizing the close.
            !tlc.applied_flags.contains(AppliedFlags::REMOVE)
                && (tlc.removed_confirmed_at.is_none() || !has_pending_remove_effect(state, tlc))
                && (
                    // Outgoing adds excluded from the confirmed commitment cannot pay on-chain,
                    // including Committed TLCs that received peer RevokeAndAckV2 before the peer
                    // echoed CommitmentSignedV2 onto our local commitment.
                    (matches!(
                        tlc.outbound_status(),
                        OutboundTlcStatus::LocalAnnounced | OutboundTlcStatus::Committed
                    ) && tlc.removed_reason.is_none())
                        // Peer-failed removals already folded out of the confirmed commitment
                        // refunded our balance on-chain; finish delivering the failure locally.
                        || matches!(tlc.removed_reason, Some(RemoveTlcReason::RemoveTlcFail(_)))
                )
        })
        .filter(|tlc| {
            // Included TLCs must follow normal on-chain resolution, even if LocalAnnounced.
            !settlement_record_includes_tlc(&record, tlc.tlc_id)
        })
        .map(|tlc| OnChainTimeoutSettledTlc {
            upstream_tlc_key: tlc.upstream_tlc_key,
            tlc_id: tlc.tlc_id,
            payment_hash: tlc.payment_hash,
            shared_secret: tlc.shared_secret,
            recorded_fail: match &tlc.removed_reason {
                Some(RemoveTlcReason::RemoveTlcFail(packet)) => Some(packet.clone()),
                _ => None,
            },
            role: match tlc.forwarding_tlc {
                // Forwarded payments must propagate the failure to the upstream channel.
                Some((forwarding_channel_id, forwarding_tlc_id)) => {
                    OnChainTimeoutTlcRole::Forwarded {
                        forwarding_channel_id,
                        forwarding_tlc_id,
                    }
                }
                // Locally originated TLCs notify the payer attempt, if one exists.
                None => OnChainTimeoutTlcRole::OriginPayer {
                    attempt_id: tlc.attempt_id,
                },
            },
        })
        .collect()
}

/// Offered and received fulfillments already folded into a confirmed commitment's balances
/// before the off-chain remove handshake finished must still settle upstream, notify the payer,
/// or settle the payee invoice.
pub(crate) fn collect_onchain_excluded_fulfilled_tlcs(
    state: &ChannelActorState,
    store: &impl ChannelActorStateStore,
) -> Vec<OnChainFulfilledTlc> {
    let Some(record) = verified_non_revoked_shutdown_record(state, store) else {
        return vec![];
    };
    state
        .tlc_state
        .all_tlcs()
        .filter_map(|tlc| {
            if tlc.applied_flags.contains(AppliedFlags::REMOVE) {
                return None;
            }
            // Check `RemoveTlcFulfill` before scanning the snapshot so unfulfilled offers are
            // skipped in O(1) rather than scanning `record.settlement_data.tlcs`.
            let Some(RemoveTlcReason::RemoveTlcFulfill(fulfill)) = &tlc.removed_reason else {
                return None;
            };
            // A crash between setting `removed_confirmed_at` and enqueueing `remove_effects`
            // leaves `AppliedFlags::REMOVE` clear and the outbox empty; still deliver it here.
            if tlc.removed_confirmed_at.is_some() && has_pending_remove_effect(state, tlc) {
                return None;
            }
            if settlement_record_includes_tlc(&record, tlc.tlc_id) {
                return None;
            }
            if Hash256::from(tlc.hash_algorithm.hash(fulfill.payment_preimage)) != tlc.payment_hash
            {
                return None;
            }
            Some(OnChainFulfilledTlc {
                upstream_tlc_key: tlc.upstream_tlc_key,
                tlc_id: tlc.tlc_id,
                forwarding_tlc: tlc.forwarding_tlc,
                payment_hash: tlc.payment_hash,
                attempt_id: tlc.attempt_id,
                preimage: fulfill.payment_preimage,
            })
        })
        .collect()
}

pub(crate) fn collect_onchain_timeout_settled_tlcs(
    state: &ChannelActorState,
    store: &impl ChannelActorStateStore,
    expect_expiry: u64,
) -> Vec<OnChainTimeoutSettledTlc> {
    let channel_id = state.get_id();
    // Live-channel expiry handling still uses `get_expired_offered_tlcs`, which omits
    // LocalAnnounced TLCs because they are not in the local commitment. On-chain timeout
    // reconciliation must include them: a signed remote commitment already contains the TLC.
    state
        .tlc_state
        .offered_tlcs
        .tlcs
        .iter()
        .filter(|tlc| !tlc.applied_flags.contains(AppliedFlags::REMOVE))
        .filter(|tlc| tlc.removed_confirmed_at.is_none())
        .filter_map(|tlc| {
            match resolve_onchain_tlc(
                &channel_id,
                store,
                tlc.tlc_id,
                tlc.payment_hash,
                tlc.hash_algorithm,
            ) {
                OnChainTlcResolution::SettledWithoutPreimage if tlc.expiry < expect_expiry => {}
                OnChainTlcResolution::SettledWithInvalidPreimage => {}
                _ => return None,
            }

            let role = match tlc.forwarding_tlc {
                Some((forwarding_channel_id, forwarding_tlc_id)) => {
                    OnChainTimeoutTlcRole::Forwarded {
                        forwarding_channel_id,
                        forwarding_tlc_id,
                    }
                }
                None => OnChainTimeoutTlcRole::OriginPayer {
                    attempt_id: tlc.attempt_id,
                },
            };

            Some(OnChainTimeoutSettledTlc {
                upstream_tlc_key: tlc.upstream_tlc_key,
                tlc_id: tlc.tlc_id,
                payment_hash: tlc.payment_hash,
                shared_secret: tlc.shared_secret,
                recorded_fail: None,
                role,
            })
        })
        .collect()
}

/// Revalidate a payer failure against durable chain evidence before delivery or acknowledgement.
pub(crate) fn collect_onchain_payer_failures(
    state: &ChannelActorState,
    store: &impl ChannelActorStateStore,
) -> Vec<(OnChainTimeoutSettledTlc, TlcErrorCode)> {
    let expect_expiry = crate::now_timestamp_as_millis_u64().saturating_add(tlc_expiry_delay(
        &EpochNumberWithFraction::from_full_value(state.commitment_delay_epoch),
    ));
    collect_onchain_excluded_tlcs(state, store)
        .into_iter()
        .map(|tlc| (tlc, TlcErrorCode::PermanentChannelFailure))
        .chain(
            collect_onchain_timeout_settled_tlcs(state, store, expect_expiry)
                .into_iter()
                .map(|tlc| (tlc, TlcErrorCode::ExpiryTooSoon)),
        )
        .filter(|(tlc, _)| matches!(tlc.role, OnChainTimeoutTlcRole::OriginPayer { .. }))
        .collect()
}

pub(crate) fn collect_onchain_received_timeout_settled_tlcs(
    state: &ChannelActorState,
    store: &impl ChannelActorStateStore,
) -> Vec<OnChainReceivedTimeoutSettledTlc> {
    let channel_id = state.get_id();
    state
        .tlc_state
        .received_tlcs
        .tlcs
        .iter()
        .filter(|tlc| {
            tlc.removed_confirmed_at.is_none()
                && !tlc.applied_flags.contains(AppliedFlags::REMOVE)
                && (can_reconcile_onchain_fulfillment(tlc) || tlc.removed_reason.is_some())
        })
        .filter(|tlc| {
            matches!(
                resolve_onchain_tlc(
                    &channel_id,
                    store,
                    tlc.tlc_id,
                    tlc.payment_hash,
                    tlc.hash_algorithm,
                ),
                OnChainTlcResolution::SettledWithoutPreimage
                    | OnChainTlcResolution::SettledWithInvalidPreimage
            )
        })
        .map(|tlc| {
            let TLCId::Received(tlc_id) = tlc.tlc_id else {
                unreachable!("received TLC list contains only received TLCs");
            };
            OnChainReceivedTimeoutSettledTlc { tlc_id }
        })
        .collect()
}

/// Returns true when any TLC included in the active settlement snapshot remains unresolved.
pub(crate) fn has_unresolved_onchain_tlcs_for_snapshot(
    state: &ChannelActorState,
    snapshot: &SettlementData,
    for_remote: bool,
) -> bool {
    snapshot.tlcs.iter().any(|settlement_tlc| {
        let tlc_id = if for_remote {
            settlement_tlc.tlc_id
        } else {
            settlement_tlc.tlc_id.flip()
        };
        let Some(tlc) = state.tlc_state.get(&tlc_id) else {
            // A TLC present in the active settlement snapshot that is missing from local state
            // must conservatively block settlement.
            return true;
        };
        can_reconcile_onchain_fulfillment(tlc)
    })
}

/// Check the matching shutdown snapshot; a force-close without a valid snapshot must keep waiting.
pub(crate) fn has_unresolved_onchain_tlcs(
    state: &ChannelActorState,
    store: &impl ChannelActorStateStore,
) -> bool {
    if let Some(record) = state.load_shutdown_settlement_record(store) {
        return has_unresolved_onchain_tlcs_for_snapshot(
            state,
            &record.settlement_data,
            record.for_remote,
        ) || record.settlement_data.tlcs.iter().any(|settlement_tlc| {
            let tlc_id = if record.for_remote {
                settlement_tlc.tlc_id
            } else {
                settlement_tlc.tlc_id.flip()
            };
            let Some(tlc) = state.tlc_state.get(&tlc_id) else {
                return false;
            };
            // A peer fail is not a terminal payer outcome. Preserve recovery while evidence
            // is unknown or payer fulfillment is pending. Proven timeouts retain their
            // existing failure path rather than waiting for a fulfillment acknowledgement.
            is_uncommitted_payer_failure(tlc)
                && !matches!(
                    resolve_onchain_tlc(
                        &state.get_id(),
                        store,
                        tlc_id,
                        tlc.payment_hash,
                        tlc.hash_algorithm
                    ),
                    OnChainTlcResolution::SettledWithoutPreimage
                )
        });
    }
    if matches!(state.state, ChannelState::Closed(flags)
        if flags.intersects(CloseFlags::UNCOOPERATIVE_LOCAL | CloseFlags::UNCOOPERATIVE_REMOTE))
    {
        // An empty current TLC list is not evidence about the historical commitment.
        // Keep recovery scheduled until its snapshot is known and verified.
        return true;
    }
    state
        .tlc_state
        .all_tlcs()
        .any(can_reconcile_onchain_fulfillment)
}

pub(crate) fn can_reconcile_onchain_fulfillment(tlc: &TlcInfo) -> bool {
    if tlc.removed_confirmed_at.is_some() {
        return false;
    }

    if tlc.removed_reason.is_some() {
        // A peer removal during force-close may never finish its handshake. Its reason is
        // not final: even a failed TLC can still be fulfilled on-chain. Keep the forwarded
        // TLC pending until the chain outcome has been durably delivered upstream.
        return tlc.is_offered()
            && tlc.forwarding_tlc.is_some()
            && !tlc.applied_flags.contains(AppliedFlags::REMOVE);
    }

    if tlc.is_offered() {
        matches!(
            tlc.outbound_status(),
            OutboundTlcStatus::LocalAnnounced | OutboundTlcStatus::Committed
        )
    } else {
        matches!(
            tlc.inbound_status(),
            InboundTlcStatus::AnnounceWaitPrevAck
                | InboundTlcStatus::AnnounceWaitAck
                | InboundTlcStatus::Committed
        )
    }
}
