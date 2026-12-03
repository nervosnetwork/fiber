//! High-speed deterministic stateful fuzzing / property tests for pure state machines.
//!
//! Zero I/O, seeded via `StdRng`, covering:
//! 1. `SettleTlcSetCommand` (invoice/channel/TLC settlement & crash-restart idempotency)
//! 2. Channel policy & fee parameter boundaries (`check_open_channel_parameters`,
//!    `check_tlc_fee_proportional_millionths`, `ChannelActorState` accept/policy checks)
//! 3. `CchOrderStateMachine` (ReceiveBTC & SendBTC event interleavings, expiry, replays)

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::Duration;

use ckb_types::core::EpochNumberWithFraction;
use ckb_types::packed::Script;
use ckb_types::prelude::{Builder, Entity, Pack};
use fiber_types::{
    AppliedFlags, ChannelActorData, ChannelConstraints, ChannelState, ChannelTlcInfo,
    ChannelUpdateInfo, CloseFlags, CommitmentNumbers, Hash256, HashAlgorithm, InMemorySigner,
    InboundTlcStatus, RemoveTlcFulfill, RemoveTlcReason, RetryableTlcOperation, ShuttingDownFlags,
    TLCId, TlcErr, TlcErrPacket, TlcErrorCode, TlcInfo, TlcState, TlcStatus,
};
use rand::rngs::StdRng;
use rand::{Rng, RngCore, SeedableRng};

use crate::fiber::channel::{
    occupied_capacity, tlc_expiry_delay, ChannelActorState, ChannelActorStateStore,
    DEFAULT_COMMITMENT_FEE_RATE, DEFAULT_FEE_RATE, MAX_COMMITMENT_DELAY_EPOCHS,
    MAX_TLC_NUMBER_IN_FLIGHT, MIN_COMMITMENT_DELAY_EPOCHS,
};
use crate::fiber::config::{
    DEFAULT_MIN_SHUTDOWN_FEE, MAX_PAYMENT_TLC_EXPIRY_LIMIT, MIN_TLC_EXPIRY_DELTA,
};
use crate::fiber::fee::{
    calculate_fee_with_base, calculate_tlc_forward_fee, check_commitment_reserved_fee,
    check_open_channel_parameters, check_tlc_delta_with_epochs,
    check_tlc_fee_proportional_millionths, checked_calculate_commitment_tx_fee,
    checked_calculate_shutdown_tx_fee, MAX_COMMITMENT_FEE_RATE, MAX_FUNDING_FEE_RATE,
    MAX_TLC_FEE_PROPORTIONAL_MILLIONTHS,
};
use crate::fiber::settle_tlc_set_command::{SettleTlcSetCommand, TlcSettlement};
use crate::fiber::types::HoldTlc;
use crate::invoice::PreimageStore;
use crate::invoice::{CkbInvoice, CkbInvoiceStatus, Currency, InvoiceBuilder, InvoiceStore};
use crate::now_timestamp_as_millis_u64;
use crate::time::SystemTime;

use super::MockStore;

// ============================================================================
// Shared deterministic generators
// ============================================================================

fn det_hash(rng: &mut StdRng) -> Hash256 {
    let mut bytes = [0u8; 32];
    rng.fill_bytes(&mut bytes);
    Hash256::from(bytes)
}

fn det_udt_script(tag: u8) -> Script {
    let mut code_hash = [0u8; 32];
    code_hash[0] = tag;
    Script::new_builder()
        .code_hash(code_hash.pack())
        .hash_type(ckb_types::core::ScriptHashType::Type)
        .args([tag; 20].pack())
        .build()
}

struct ChannelTemplate {
    base: ChannelActorState,
}

impl ChannelTemplate {
    fn new(local_seed: [u8; 32], remote_seed: [u8; 32]) -> Self {
        let signer = InMemorySigner::generate_from_seed(&local_seed);
        let local_pubkey = signer.get_base_public_keys().funding_pubkey;
        let remote_pubkey = InMemorySigner::generate_from_seed(&remote_seed)
            .get_base_public_keys()
            .funding_pubkey;
        let dummy_id = Hash256::from(local_seed);
        let base = ChannelActorState {
            channel_signer: crate::fiber::channel_signer::ChannelSigner::local(signer.clone()),
            core: ChannelActorData {
                state: ChannelState::ChannelReady,
                signing_context: Default::default(),
                public_channel_info: None,
                local_tlc_info: ChannelTlcInfo::default(),
                remote_tlc_info: None,
                local_pubkey,
                remote_pubkey,
                id: dummy_id,
                funding_tx: None,
                funding_tx_confirmed_at: None,
                funding_udt_type_script: None,
                is_acceptor: false,
                is_one_way: false,
                to_local_amount: 0,
                to_remote_amount: 0,
                local_reserved_ckb_amount: 0,
                remote_reserved_ckb_amount: 0,
                commitment_fee_rate: 0,
                commitment_delay_epoch: 0,
                funding_fee_rate: 0,
                session: crate::fiber::session::new_session(dummy_id, &signer.funding_key, None),
                local_channel_public_keys: signer.get_base_public_keys(),
                signer: Some(signer),
                commitment_numbers: CommitmentNumbers::default(),
                local_constraints: ChannelConstraints::default(),
                remote_constraints: ChannelConstraints::default(),
                tlc_state: TlcState::default(),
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
                connectivity_state: fiber_types::ChannelConnectivityState::Online,
                pending_replay_updates: vec![],
                last_was_revoke: false,
                external_funding: None,
                channel_features: Default::default(),
                created_at: SystemTime::now(),
            },
            waiting_peer_response: None,
            reestablish_timer: None,
            recovery_peer_v2: None,
            network: None,
            scheduled_channel_update_handle: None,
            pending_notify_settle_tlcs: vec![],
            pending_removed_hold_tlcs: vec![],
            pending_remove_effects_v2: 0,
            pending_payment_notifications: Default::default(),
            replayed_tlc_updates_v2: 0,
            resigning_outgoing_v2: false,
            defer_peer_tlc_updates: false,
            deferred_peer_tlc_updates: VecDeque::new(),
            ephemeral_config: Default::default(),
            funding_abort_detail: None,
            private_key: None,
            needs_backup: false,
            pending_messages: Default::default(),
            musig2_agg_context_local_first: Default::default(),
            musig2_agg_context_remote_first: Default::default(),
        };
        Self { base }
    }

    fn build(
        &self,
        channel_id: Hash256,
        state: ChannelState,
        funding_udt_type_script: Option<Script>,
        tlcs: Vec<TlcInfo>,
        retryable_tlc_operations: VecDeque<RetryableTlcOperation>,
    ) -> ChannelActorState {
        let mut ch = self.base.clone();
        let next_id = tlcs
            .iter()
            .map(|t| t.id().saturating_add(1))
            .max()
            .unwrap_or(0);
        ch.core.id = channel_id;
        ch.core.state = state;
        ch.core.funding_udt_type_script = funding_udt_type_script;
        ch.core.tlc_state.received_tlcs.tlcs = tlcs;
        ch.core.tlc_state.received_tlcs.next_tlc_id = next_id;
        ch.core.retryable_tlc_operations = retryable_tlc_operations;
        ch
    }
}

fn build_fuzz_invoice(
    rng: &mut StdRng,
    payment_hash: Hash256,
    amount: Option<u128>,
    allow_mpp: bool,
    udt_type_script: Option<Script>,
    hash_algorithm: HashAlgorithm,
) -> CkbInvoice {
    let mut builder = InvoiceBuilder::new(Currency::Fibd)
        .payment_hash(payment_hash)
        .amount(amount)
        .hash_algorithm(hash_algorithm)
        .expiry_time(Duration::from_secs(3600));

    if let Some(script) = udt_type_script {
        builder = builder.udt_type_script(script);
    }
    if allow_mpp {
        builder = builder.allow_mpp(true).payment_secret(det_hash(rng));
    }
    builder.build().expect("build fuzz invoice")
}

fn pick_channel_state(rng: &mut StdRng) -> ChannelState {
    match rng.random_range(0..8) {
        0..=3 => ChannelState::ChannelReady,
        4 => ChannelState::Closed(CloseFlags::WAITING_ONCHAIN_SETTLEMENT),
        5 => ChannelState::Closed(CloseFlags::empty()),
        6 => ChannelState::ShuttingDown(ShuttingDownFlags::WAITING_COMMITMENT_CONFIRMATION),
        _ => ChannelState::Stale,
    }
}

fn pick_udt_script(rng: &mut StdRng, expected: &Option<Script>) -> Option<Script> {
    match rng.random_range(0..10) {
        0..=7 => expected.clone(),
        8 => None,
        _ => Some(det_udt_script(rng.random_range(1..=3))),
    }
}

fn pick_hash_algorithm(rng: &mut StdRng, expected: HashAlgorithm) -> HashAlgorithm {
    if rng.random_bool(0.8) {
        expected
    } else {
        match expected {
            HashAlgorithm::CkbHash => HashAlgorithm::Sha256,
            HashAlgorithm::Sha256 => HashAlgorithm::CkbHash,
        }
    }
}

fn is_fulfill(s: &TlcSettlement) -> bool {
    matches!(
        s.remove_tlc_command().reason,
        RemoveTlcReason::RemoveTlcFulfill(_)
    )
}

fn is_fail(s: &TlcSettlement) -> bool {
    matches!(
        s.remove_tlc_command().reason,
        RemoveTlcReason::RemoveTlcFail(_)
    )
}

fn is_closed_awaiting_onchain(state: ChannelState) -> bool {
    match state {
        ChannelState::Closed(flags) => flags.contains(CloseFlags::WAITING_ONCHAIN_SETTLEMENT),
        ChannelState::ShuttingDown(flags) => {
            flags.contains(ShuttingDownFlags::WAITING_COMMITMENT_CONFIRMATION)
        }
        _ => false,
    }
}

#[derive(Clone)]
struct FuzzTlcRecord {
    channel_id: Hash256,
    tlc_id: u64,
    channel_state: ChannelState,
    channel_udt: Option<Script>,
    amount: u128,
    total_amount: Option<u128>,
    hash_algorithm: HashAlgorithm,
    applied_add: bool,
    is_forwarding: bool,
    is_failed_or_queued_fail: bool,
    expiry: u64,
    status: TlcStatus,
}

// ============================================================================
// Pillar 3.1: SettleTlcSetCommand Stateful Fuzzer
// ============================================================================

#[test]
fn fuzz_settle_tlc_set_command_stale_channels_never_receive_open_invoice() {
    let tpl = ChannelTemplate::new([11u8; 32], [12u8; 32]);
    let now = now_timestamp_as_millis_u64();

    for seed in 0u64..512 {
        let mut rng = StdRng::seed_from_u64(0x57A1_E000u64.wrapping_add(seed));
        let preimage = det_hash(&mut rng);
        let hash_algo = if rng.random_bool(0.5) {
            HashAlgorithm::CkbHash
        } else {
            HashAlgorithm::Sha256
        };
        let payment_hash = Hash256::from(hash_algo.hash(preimage));
        let allow_mpp = rng.random_bool(0.5);
        let is_hold = rng.random_bool(0.5);
        let invoice_amount = if rng.random_bool(0.75) {
            Some(rng.random_range(1u128..=10_000))
        } else {
            None
        };
        let invoice_udt = if rng.random_bool(0.3) {
            Some(det_udt_script(1))
        } else {
            None
        };

        let invoice = build_fuzz_invoice(
            &mut rng,
            payment_hash,
            invoice_amount,
            allow_mpp,
            invoice_udt.clone(),
            hash_algo,
        );

        let store = MockStore::new();
        store.insert_invoice(invoice, None).expect("insert invoice");
        if !is_hold {
            store.insert_preimage(payment_hash, preimage);
        }

        let num_channels = rng.random_range(1..=5);
        let mut channel_tlc_ids = Vec::new();
        let target = invoice_amount.unwrap_or(1_000);

        for c in 0..num_channels {
            let channel_id = det_hash(&mut rng);
            let tlc_id = c as u64;
            let tlc = TlcInfo {
                upstream_tlc_key: None,
                status: TlcStatus::Inbound(InboundTlcStatus::Committed),
                tlc_id: TLCId::Received(tlc_id),
                amount: target.saturating_add(rng.random_range(0u128..=500)),
                payment_hash,
                total_amount: if allow_mpp { Some(target) } else { None },
                payment_secret: None,
                attempt_id: None,
                expiry: now + 600_000,
                hash_algorithm: hash_algo,
                onion_packet: None,
                shared_secret: [7u8; 32],
                is_trampoline_hop: false,
                created_at: CommitmentNumbers::default(),
                removed_reason: None,
                removed_confirmed_at: None,
                applied_flags: AppliedFlags::ADD,
                forwarding_tlc: None,
            };
            let state = tpl.build(
                channel_id,
                ChannelState::Stale,
                invoice_udt.clone(),
                vec![tlc],
                VecDeque::new(),
            );
            store.insert_channel_actor_state_for_test(state);
            store.insert_payment_hold_tlc(
                payment_hash,
                HoldTlc {
                    channel_id,
                    tlc_id,
                    hold_expire_at: now + 600_000,
                },
            );
            channel_tlc_ids.push((channel_id, tlc_id));
        }

        let settlements_hold = SettleTlcSetCommand::new_hold_tlc_set(payment_hash, &store).run();
        assert!(
            settlements_hold.is_empty(),
            "seed={seed}: Stale channels must never emit hold settlements"
        );
        assert_eq!(
            store.get_invoice_status(&payment_hash),
            Some(CkbInvoiceStatus::Open),
            "seed={seed}: Stale channels must never transition Open invoice to Received (hold)"
        );

        let settlements_imm =
            SettleTlcSetCommand::new_immediate_tlc_set(payment_hash, channel_tlc_ids, &store).run();
        assert!(
            settlements_imm.is_empty(),
            "seed={seed}: Stale channels must never emit immediate settlements"
        );
        assert_eq!(
            store.get_invoice_status(&payment_hash),
            Some(CkbInvoiceStatus::Open),
            "seed={seed}: Stale channels must never transition Open invoice to Received (immediate)"
        );
    }
}

#[test]
fn fuzz_settle_tlc_set_command_mixed_state_invariants() {
    let tpl = ChannelTemplate::new([21u8; 32], [22u8; 32]);
    let now = now_timestamp_as_millis_u64();

    for seed in 0u64..600 {
        let mut rng = StdRng::seed_from_u64(0x5E77_1E00u64.wrapping_add(seed));
        let preimage = det_hash(&mut rng);
        let hash_algo = if rng.random_bool(0.5) {
            HashAlgorithm::CkbHash
        } else {
            HashAlgorithm::Sha256
        };
        let payment_hash = Hash256::from(hash_algo.hash(preimage));
        let allow_mpp = rng.random_bool(0.55);
        let is_hold_invoice = rng.random_bool(0.3);
        let use_hold_command = is_hold_invoice || allow_mpp || rng.random_bool(0.4);
        let invoice_amount = if rng.random_bool(0.75) {
            Some(rng.random_range(10u128..=2_000))
        } else {
            None
        };
        let invoice_udt = match rng.random_range(0..3) {
            0 => None,
            1 => Some(det_udt_script(1)),
            _ => Some(det_udt_script(2)),
        };

        let invoice = build_fuzz_invoice(
            &mut rng,
            payment_hash,
            invoice_amount,
            allow_mpp,
            invoice_udt.clone(),
            hash_algo,
        );

        let store = MockStore::new();
        store
            .insert_invoice(invoice.clone(), None)
            .expect("insert invoice");
        if !is_hold_invoice {
            store.insert_preimage(payment_hash, preimage);
        }

        let declared_mpp_total = invoice_amount
            .map(|amt| match rng.random_range(0..5) {
                0 => amt.saturating_sub(1),
                1..=3 => amt,
                _ => amt.saturating_add(rng.random_range(1..=500)),
            })
            .unwrap_or_else(|| rng.random_range(10u128..=2_000));

        let num_channels = rng.random_range(1..=6);
        let mut records: HashMap<(Hash256, u64), FuzzTlcRecord> = HashMap::new();
        let mut input_order: Vec<(Hash256, u64)> = Vec::new();
        let mut tlc_counter = 0u64;

        for _ in 0..num_channels {
            let channel_id = det_hash(&mut rng);
            let channel_state = pick_channel_state(&mut rng);
            let channel_udt = pick_udt_script(&mut rng, &invoice_udt);
            let tlcs_in_ch = rng.random_range(1..=3);
            let mut tlcs = Vec::new();
            let mut retryable_ops = VecDeque::new();

            for _ in 0..tlcs_in_ch {
                let tlc_id = tlc_counter;
                tlc_counter += 1;

                let amount = match rng.random_range(0..6) {
                    0 => 0,
                    1 => rng.random_range(1u128..=300),
                    2..=3 => rng.random_range(200u128..=1_200),
                    4 => invoice_amount.unwrap_or(declared_mpp_total),
                    _ => rng.random_range(1_000u128..=3_000),
                };

                let total_amount = if allow_mpp {
                    match rng.random_range(0..10) {
                        0..=7 => Some(declared_mpp_total),
                        8 => None,
                        _ => Some(declared_mpp_total.saturating_add(77)),
                    }
                } else if rng.random_bool(0.2) {
                    Some(amount)
                } else {
                    None
                };

                let tlc_hash_algo = pick_hash_algorithm(&mut rng, hash_algo);
                let applied_flags = match rng.random_range(0..10) {
                    0..=7 => AppliedFlags::ADD,
                    8 => AppliedFlags::empty(),
                    _ => AppliedFlags::ADD | AppliedFlags::REMOVE,
                };
                let applied_add = applied_flags.contains(AppliedFlags::ADD);

                let forwarding_tlc = if rng.random_bool(0.12) {
                    Some((det_hash(&mut rng), 99))
                } else {
                    None
                };

                let (removed_reason, queued_fail) = match rng.random_range(0..10) {
                    0..=7 => (None, false),
                    8 => (
                        Some(RemoveTlcReason::RemoveTlcFail(TlcErrPacket::new(
                            TlcErr::new(TlcErrorCode::TemporaryChannelFailure),
                            &[9u8; 32],
                        ))),
                        false,
                    ),
                    _ => {
                        retryable_ops.push_back(RetryableTlcOperation::RemoveTlc(
                            TLCId::Received(tlc_id),
                            RemoveTlcReason::RemoveTlcFail(TlcErrPacket::new(
                                TlcErr::new(TlcErrorCode::TemporaryChannelFailure),
                                &[9u8; 32],
                            )),
                        ));
                        (None, true)
                    }
                };
                let is_failed_or_queued_fail = removed_reason.is_some() || queued_fail;

                let expiry = if rng.random_bool(0.85) {
                    now + rng.random_range(10_000u64..=1_000_000)
                } else {
                    now.saturating_sub(rng.random_range(1u64..=10_000))
                };

                let status = match rng.random_range(0..4) {
                    0..=2 => TlcStatus::Inbound(InboundTlcStatus::Committed),
                    _ => TlcStatus::Inbound(InboundTlcStatus::LocalRemoved),
                };

                let tlc = TlcInfo {
                    upstream_tlc_key: None,
                    status: status.clone(),
                    tlc_id: TLCId::Received(tlc_id),
                    amount,
                    payment_hash,
                    total_amount,
                    payment_secret: None,
                    attempt_id: None,
                    expiry,
                    hash_algorithm: tlc_hash_algo,
                    onion_packet: None,
                    shared_secret: [5u8; 32],
                    is_trampoline_hop: false,
                    created_at: CommitmentNumbers::default(),
                    removed_reason,
                    removed_confirmed_at: None,
                    applied_flags,
                    forwarding_tlc,
                };
                tlcs.push(tlc);

                let key = (channel_id, tlc_id);
                records.insert(
                    key,
                    FuzzTlcRecord {
                        channel_id,
                        tlc_id,
                        channel_state,
                        channel_udt: channel_udt.clone(),
                        amount,
                        total_amount,
                        hash_algorithm: tlc_hash_algo,
                        applied_add,
                        is_forwarding: forwarding_tlc.is_some(),
                        is_failed_or_queued_fail,
                        expiry,
                        status,
                    },
                );

                // Register open/stale TLCs in hold/immediate inputs; closed channels sit in store.
                if !matches!(channel_state, ChannelState::Closed(_)) {
                    input_order.push(key);
                    if use_hold_command {
                        store.insert_payment_hold_tlc(
                            payment_hash,
                            HoldTlc {
                                channel_id,
                                tlc_id,
                                hold_expire_at: expiry,
                            },
                        );
                    }
                }
            }

            let state = tpl.build(channel_id, channel_state, channel_udt, tlcs, retryable_ops);
            store.insert_channel_actor_state_for_test(state);
        }

        let settlements = if use_hold_command {
            SettleTlcSetCommand::new_hold_tlc_set(payment_hash, &store).run()
        } else {
            SettleTlcSetCommand::new_immediate_tlc_set(payment_hash, input_order.clone(), &store)
                .run()
        };

        let status_after = store.get_invoice_status(&payment_hash).unwrap();

        // Invariant 1: No duplicate (channel_id, tlc_id) across settlements.
        let mut seen = HashSet::new();
        for s in &settlements {
            assert!(
                seen.insert((s.channel_id(), s.tlc_id())),
                "seed={seed}: duplicate settlement for ({:?}, {})",
                s.channel_id(),
                s.tlc_id()
            );
        }

        let fulfilled: Vec<&TlcSettlement> = settlements.iter().filter(|s| is_fulfill(s)).collect();
        let failed: Vec<&TlcSettlement> = settlements.iter().filter(|s| is_fail(s)).collect();
        assert_eq!(fulfilled.len() + failed.len(), settlements.len());

        // Invariant 2: No settlement ever emitted for Stale or Closed channels, or ineligible TLCs.
        for s in &settlements {
            let rec = &records[&(s.channel_id(), s.tlc_id())];
            assert_ne!(
                rec.channel_state,
                ChannelState::Stale,
                "seed={seed}: Stale channel must never receive a settlement"
            );
            assert!(
                !rec.channel_state.is_closed(),
                "seed={seed}: Closed channel must never receive an off-chain settlement"
            );
            assert!(
                rec.applied_add && !rec.is_forwarding && !rec.is_failed_or_queued_fail,
                "seed={seed}: unapplied/forwarding/failed TLC must never be settled"
            );
        }

        // Invariant 3: Every fulfilled TLC matches invoice asset, hash algorithm, and preimage.
        let expected_hash_algo = invoice.hash_algorithm().copied().unwrap_or_default();
        for s in &fulfilled {
            let rec = &records[&(s.channel_id(), s.tlc_id())];
            assert_eq!(
                rec.channel_udt.as_ref(),
                invoice.udt_type_script(),
                "seed={seed}: wrong UDT script TLC was fulfilled"
            );
            assert_eq!(
                rec.hash_algorithm, expected_hash_algo,
                "seed={seed}: wrong hash algorithm TLC was fulfilled"
            );
            match &s.remove_tlc_command().reason {
                RemoveTlcReason::RemoveTlcFulfill(RemoveTlcFulfill { payment_preimage }) => {
                    assert_eq!(*payment_preimage, preimage);
                }
                _ => unreachable!(),
            }
        }

        // Invariant 4: Single-path invoices never fulfill more than 1 TLC.
        if !allow_mpp {
            assert!(
                fulfilled.len() <= 1,
                "seed={seed}: single-path invoice fulfilled {} TLCs",
                fulfilled.len()
            );
        }

        // Compute external claimable amount (closed/shutting-down awaiting onchain settlement
        // that are NOT in the active input set, matching asset + hash algorithm + non-expired).
        let active_keys: HashSet<(Hash256, u64)> = input_order
            .iter()
            .copied()
            .filter(|k| {
                let r = &records[k];
                !r.channel_state.is_closed()
                    && r.channel_state != ChannelState::Stale
                    && r.applied_add
                    && !r.is_forwarding
                    && !r.is_failed_or_queued_fail
            })
            .collect();

        let external_claimable_records: Vec<&FuzzTlcRecord> = records
            .values()
            .filter(|r| {
                !active_keys.contains(&(r.channel_id, r.tlc_id))
                    && is_closed_awaiting_onchain(r.channel_state)
                    && r.applied_add
                    && !r.is_forwarding
                    && !r.is_failed_or_queued_fail
                    && r.channel_udt.as_ref() == invoice.udt_type_script()
                    && r.hash_algorithm == expected_hash_algo
                    && matches!(
                        r.status,
                        TlcStatus::Inbound(
                            InboundTlcStatus::Committed | InboundTlcStatus::LocalRemoved
                        )
                    )
                    && (allow_mpp || r.amount >= invoice.amount.unwrap_or_default())
                    && r.expiry > now
            })
            .collect();
        let external_claimable_amount: u128 = external_claimable_records
            .iter()
            .fold(0u128, |acc, r| acc.saturating_add(r.amount));

        // Invariant 5: If all non-stale channels have no eligible claimable TLCs, Open stays Open.
        let any_non_stale_eligible = records.values().any(|r| {
            r.channel_state != ChannelState::Stale
                && r.applied_add
                && !r.is_forwarding
                && !r.is_failed_or_queued_fail
                && r.channel_udt.as_ref() == invoice.udt_type_script()
                && r.hash_algorithm == expected_hash_algo
                && (!r.channel_state.is_closed() || is_closed_awaiting_onchain(r.channel_state))
        });
        if !any_non_stale_eligible {
            assert_eq!(
                status_after,
                CkbInvoiceStatus::Open,
                "seed={seed}: Open invoice transitioned to {status_after:?} with no eligible non-stale TLCs"
            );
            assert!(fulfilled.is_empty());
        }

        // Invariant 6: Fulfilled amount never underpays and never overpays (minimal prefix).
        if !fulfilled.is_empty() {
            assert!(
                !is_hold_invoice,
                "seed={seed}: hold invoice without preimage must not emit fulfillments"
            );
            assert_eq!(
                status_after,
                CkbInvoiceStatus::Received,
                "seed={seed}: fulfilling Open invoice must mark it Received"
            );

            let fulfilled_amounts: Vec<u128> = fulfilled
                .iter()
                .map(|s| records[&(s.channel_id(), s.tlc_id())].amount)
                .collect();
            let fulfilled_sum = fulfilled_amounts
                .iter()
                .copied()
                .fold(0u128, u128::saturating_add);

            if allow_mpp {
                let first_rec = &records[&(fulfilled[0].channel_id(), fulfilled[0].tlc_id())];
                let declared_total = first_rec.total_amount.unwrap_or(first_rec.amount);
                let required = invoice.amount.unwrap_or(declared_total);

                // PR #1798 #5: All fulfilled open shards AND counted external/closed shards must
                // agree on declared `total_amount`.
                for s in &fulfilled {
                    let rec = &records[&(s.channel_id(), s.tlc_id())];
                    assert_eq!(
                        rec.total_amount, first_rec.total_amount,
                        "seed={seed}: fulfilled open MPP shards disagreed on total_amount"
                    );
                }
                for ext in &external_claimable_records {
                    assert_eq!(
                        ext.total_amount, first_rec.total_amount,
                        "seed={seed}: PR #1798 #5: open and closed MPP shards disagreed on total_amount (open={:?}, closed={:?})",
                        first_rec.total_amount, ext.total_amount
                    );
                    assert_eq!(
                        ext.total_amount.unwrap_or(ext.amount),
                        declared_total,
                        "seed={seed}: PR #1798 #5: open and closed MPP shards disagreed on effective declared_total"
                    );
                }

                assert!(
                    declared_total >= invoice.amount.unwrap_or_default(),
                    "seed={seed}: fulfilled MPP set with declared_total < invoice.amount"
                );
                assert!(
                    fulfilled_sum.saturating_add(external_claimable_amount) >= required,
                    "seed={seed}: MPP underpaid: fulfilled={fulfilled_sum}, external={external_claimable_amount}, required={required}"
                );
                // Minimality: dropping the last fulfilled TLC must drop strictly below required
                // (when required > 0).
                if required > 0 {
                    let without_last = fulfilled_amounts[..fulfilled_amounts.len() - 1]
                        .iter()
                        .copied()
                        .fold(0u128, u128::saturating_add);
                    assert!(
                        without_last.saturating_add(external_claimable_amount) < required,
                        "seed={seed}: MPP overpaid (excess TLC not rejected): without_last={without_last}, external={external_claimable_amount}, required={required}"
                    );
                }
            } else {
                let required = invoice.amount.unwrap_or_default();
                assert_eq!(fulfilled.len(), 1);
                assert!(
                    fulfilled_sum >= required,
                    "seed={seed}: single-path underpaid: fulfilled={fulfilled_sum} < required={required}"
                );
            }
        }
    }
}

#[test]
fn fuzz_settle_tlc_set_command_crash_restart_idempotency() {
    let tpl = ChannelTemplate::new([31u8; 32], [32u8; 32]);
    let now = now_timestamp_as_millis_u64();

    for seed in 0u64..512 {
        let mut rng = StdRng::seed_from_u64(0xC8A5_B000u64.wrapping_add(seed));
        let preimage = det_hash(&mut rng);
        let payment_hash = Hash256::from(HashAlgorithm::CkbHash.hash(preimage));
        let allow_mpp = rng.random_bool(0.5);
        let initially_hold = rng.random_bool(0.5);
        let invoice_amount = rng.random_range(100u128..=1_000);

        let invoice = build_fuzz_invoice(
            &mut rng,
            payment_hash,
            Some(invoice_amount),
            allow_mpp,
            None,
            HashAlgorithm::CkbHash,
        );

        let store = MockStore::new();
        store.insert_invoice(invoice, None).expect("insert invoice");
        if !initially_hold {
            store.insert_preimage(payment_hash, preimage);
        }

        // Create 2..=5 ready channels with TLCs that can fulfill (and possibly overpay).
        let num_channels = rng.random_range(2..=5);
        let mut all_keys = Vec::new();
        let mut amounts = HashMap::new();
        for c in 0..num_channels {
            let channel_id = det_hash(&mut rng);
            let tlc_id = c as u64;
            let amount = if allow_mpp {
                rng.random_range(invoice_amount / 2 + 1..=invoice_amount)
            } else {
                invoice_amount + rng.random_range(0u128..=100)
            };
            let tlc = TlcInfo {
                upstream_tlc_key: None,
                status: TlcStatus::Inbound(InboundTlcStatus::Committed),
                tlc_id: TLCId::Received(tlc_id),
                amount,
                payment_hash,
                total_amount: if allow_mpp {
                    Some(invoice_amount)
                } else {
                    None
                },
                payment_secret: None,
                attempt_id: None,
                expiry: now + 600_000,
                hash_algorithm: HashAlgorithm::CkbHash,
                onion_packet: None,
                shared_secret: [3u8; 32],
                is_trampoline_hop: false,
                created_at: CommitmentNumbers::default(),
                removed_reason: None,
                removed_confirmed_at: None,
                applied_flags: AppliedFlags::ADD,
                forwarding_tlc: None,
            };
            let state = tpl.build(
                channel_id,
                ChannelState::ChannelReady,
                None,
                vec![tlc],
                VecDeque::new(),
            );
            store.insert_channel_actor_state_for_test(state);
            if allow_mpp || initially_hold {
                store.insert_payment_hold_tlc(
                    payment_hash,
                    HoldTlc {
                        channel_id,
                        tlc_id,
                        hold_expire_at: now + 600_000,
                    },
                );
            }
            all_keys.push((channel_id, tlc_id));
            amounts.insert((channel_id, tlc_id), amount);
        }

        // First run
        let first_settlements = if allow_mpp || initially_hold {
            SettleTlcSetCommand::new_hold_tlc_set(payment_hash, &store).run()
        } else {
            SettleTlcSetCommand::new_immediate_tlc_set(payment_hash, all_keys.clone(), &store).run()
        };

        let status_after_first = store.get_invoice_status(&payment_hash).unwrap();
        assert_eq!(
            status_after_first,
            CkbInvoiceStatus::Received,
            "seed={seed}: funded invoice must reach Received"
        );

        let mut ever_fulfilled: HashSet<(Hash256, u64)> = HashSet::new();
        for s in &first_settlements {
            if is_fulfill(s) {
                ever_fulfilled.insert((s.channel_id(), s.tlc_id()));
            }
        }

        // Simulate 4..=8 crash-restart cycles
        let steps = rng.random_range(4..=8);
        for step in 0..steps {
            match rng.random_range(0..5) {
                0 => {
                    // Re-run new_hold_tlc_set on already-Received invoice: must be a no-op.
                    let rerun = SettleTlcSetCommand::new_hold_tlc_set(payment_hash, &store).run();
                    assert!(
                        rerun.is_empty(),
                        "seed={seed} step={step}: new_hold_tlc_set on Received invoice must skip all"
                    );
                    assert_eq!(
                        store.get_invoice_status(&payment_hash),
                        Some(CkbInvoiceStatus::Received)
                    );
                }
                1 => {
                    // Reveal preimage if not yet revealed, then run received-hold recovery.
                    store.insert_preimage(payment_hash, preimage);
                    let rerun =
                        SettleTlcSetCommand::new_received_hold_tlc_set(payment_hash, &store).run();
                    for s in &rerun {
                        if is_fulfill(s) {
                            ever_fulfilled.insert((s.channel_id(), s.tlc_id()));
                        }
                    }
                    assert_eq!(
                        store.get_invoice_status(&payment_hash),
                        Some(CkbInvoiceStatus::Received),
                        "seed={seed} step={step}: invoice status corrupted on received-hold retry"
                    );
                }
                2 => {
                    // Partially apply one already-fulfilled TLC to its channel and remove from hold set.
                    if let Some(&(ch_id, tlc_id)) = ever_fulfilled.iter().next() {
                        if let Some(mut st) = store.get_channel_actor_state(&ch_id) {
                            if let Some(tlc) = st
                                .core
                                .tlc_state
                                .received_tlcs
                                .tlcs
                                .iter_mut()
                                .find(|t| t.id() == tlc_id)
                            {
                                tlc.removed_reason =
                                    Some(RemoveTlcReason::RemoveTlcFulfill(RemoveTlcFulfill {
                                        payment_preimage: preimage,
                                    }));
                            }
                            store.insert_channel_actor_state_for_test(st);
                        }
                        store.remove_payment_hold_tlc(&payment_hash, &ch_id, tlc_id);
                    }
                    let rerun =
                        SettleTlcSetCommand::new_received_hold_tlc_set(payment_hash, &store).run();
                    for s in &rerun {
                        if is_fulfill(s) {
                            ever_fulfilled.insert((s.channel_id(), s.tlc_id()));
                        }
                    }
                    assert_eq!(
                        store.get_invoice_status(&payment_hash),
                        Some(CkbInvoiceStatus::Received)
                    );
                }
                3 => {
                    // Competing immediate settlement attempt on already-Received invoice: must reject all.
                    let competing = SettleTlcSetCommand::new_immediate_tlc_set(
                        payment_hash,
                        all_keys.clone(),
                        &store,
                    )
                    .run();
                    assert!(
                        competing.iter().all(is_fail),
                        "seed={seed} step={step}: immediate settlement on Received invoice must only reject"
                    );
                    assert_eq!(
                        store.get_invoice_status(&payment_hash),
                        Some(CkbInvoiceStatus::Received)
                    );
                }
                _ => {
                    // Re-run received-hold recovery without changing store: must be idempotent.
                    let run_a =
                        SettleTlcSetCommand::new_received_hold_tlc_set(payment_hash, &store).run();
                    let run_b =
                        SettleTlcSetCommand::new_received_hold_tlc_set(payment_hash, &store).run();
                    let sig_a: Vec<(Hash256, u64, bool)> = run_a
                        .iter()
                        .map(|s| (s.channel_id(), s.tlc_id(), is_fulfill(s)))
                        .collect();
                    let sig_b: Vec<(Hash256, u64, bool)> = run_b
                        .iter()
                        .map(|s| (s.channel_id(), s.tlc_id(), is_fulfill(s)))
                        .collect();
                    assert_eq!(
                        sig_a, sig_b,
                        "seed={seed} step={step}: repeated received-hold runs must be identical"
                    );
                    assert_eq!(
                        store.get_invoice_status(&payment_hash),
                        Some(CkbInvoiceStatus::Received)
                    );
                }
            }

            if !allow_mpp {
                assert!(
                    ever_fulfilled.len() <= 1,
                    "seed={seed} step={step}: single-path crash recovery fulfilled >1 TLC: {ever_fulfilled:?}"
                );
            }
        }

        // Terminal invoice statuses (Paid/Cancelled/Expired) must never revert to Received,
        // and Cancelled/Expired (as well as single-path Paid) must never fulfill.
        for terminal in [
            CkbInvoiceStatus::Paid,
            CkbInvoiceStatus::Cancelled,
            CkbInvoiceStatus::Expired,
        ] {
            store
                .update_invoice_status(&payment_hash, terminal)
                .expect("set terminal status");
            let res_hold =
                SettleTlcSetCommand::new_received_hold_tlc_set(payment_hash, &store).run();
            if terminal != CkbInvoiceStatus::Paid || !allow_mpp {
                assert!(
                    res_hold.iter().all(is_fail),
                    "seed={seed}: terminal invoice {terminal:?} must never fulfill"
                );
            }
            assert_eq!(
                store.get_invoice_status(&payment_hash),
                Some(terminal),
                "seed={seed}: terminal status {terminal:?} was corrupted"
            );
        }
    }
}

// ============================================================================
// Pillar 3.2: Channel Policy & Fee Boundary Fuzzer
// ============================================================================

fn pick_extreme_u64(rng: &mut StdRng) -> u64 {
    match rng.random_range(0..16) {
        0 => 0,
        1 => 1,
        2 => DEFAULT_FEE_RATE.saturating_sub(1),
        3 => DEFAULT_FEE_RATE,
        4 => MAX_FUNDING_FEE_RATE,
        5 => MAX_FUNDING_FEE_RATE + 1,
        6 => DEFAULT_COMMITMENT_FEE_RATE.saturating_sub(1),
        7 => DEFAULT_COMMITMENT_FEE_RATE,
        8 => MAX_COMMITMENT_FEE_RATE,
        9 => MAX_COMMITMENT_FEE_RATE + 1,
        10 => MAX_TLC_NUMBER_IN_FLIGHT,
        11 => MAX_TLC_NUMBER_IN_FLIGHT + 1,
        12 => u64::MAX - DEFAULT_MIN_SHUTDOWN_FEE,
        13 => u64::MAX - 1,
        14 => u64::MAX,
        _ => rng.random(),
    }
}

fn pick_extreme_u128(rng: &mut StdRng) -> u128 {
    match rng.random_range(0..12) {
        0 => 0,
        1 => 1,
        2 => 1_000_000,
        3 => u64::MAX as u128 - 1,
        4 => u64::MAX as u128,
        5 => u64::MAX as u128 + 1,
        6 => (u64::MAX as u128) * 2,
        7 => u128::MAX / 2,
        8 => u128::MAX - 1,
        9 => u128::MAX,
        _ => rng.random(),
    }
}

fn pick_extreme_epoch(rng: &mut StdRng) -> u64 {
    match rng.random_range(0..10) {
        0 => 0,
        1 => 1,
        2 => u64::MAX,
        3 => EpochNumberWithFraction::new(MIN_COMMITMENT_DELAY_EPOCHS.saturating_sub(1), 0, 1)
            .full_value(),
        4 => EpochNumberWithFraction::new(MIN_COMMITMENT_DELAY_EPOCHS, 0, 1).full_value(),
        5 => EpochNumberWithFraction::new(MAX_COMMITMENT_DELAY_EPOCHS, 0, 1).full_value(),
        6 => EpochNumberWithFraction::new(MAX_COMMITMENT_DELAY_EPOCHS + 1, 0, 1).full_value(),
        7 => {
            // Valid fractional epoch within bounds
            let num = rng.random_range(MIN_COMMITMENT_DELAY_EPOCHS..MAX_COMMITMENT_DELAY_EPOCHS);
            EpochNumberWithFraction::new(num, 1, 2).full_value()
        }
        8 => {
            // Malformed epoch: index >= length (set via raw bits)
            EpochNumberWithFraction::new_unchecked(MIN_COMMITMENT_DELAY_EPOCHS, 5, 3).full_value()
        }
        _ => rng.random(),
    }
}

fn pick_fuzz_script(rng: &mut StdRng) -> Script {
    match rng.random_range(0..6) {
        0 => Script::default(),
        1 => Script::new_builder().args([0u8; 20].pack()).build(),
        2 => Script::new_builder().args(vec![0xABu8; 256].pack()).build(),
        3 => Script::new_builder()
            .args(vec![0xCDu8; 2_048].pack())
            .build(),
        4 => {
            // Invalid hash_type byte
            Script::new_builder()
                .hash_type(99u8)
                .args([0u8; 20].pack())
                .build()
        }
        _ => det_udt_script(rng.random_range(1..=4)),
    }
}

#[test]
fn fuzz_open_channel_parameters_and_fee_boundaries() {
    let mut rng = StdRng::seed_from_u64(0xFEE0_B000);

    // 1. Exact boundary sweep for check_tlc_fee_proportional_millionths
    let fee_boundaries = [
        0u128,
        1,
        1_000,
        1_000_000,
        MAX_TLC_FEE_PROPORTIONAL_MILLIONTHS - 1,
        MAX_TLC_FEE_PROPORTIONAL_MILLIONTHS,
        MAX_TLC_FEE_PROPORTIONAL_MILLIONTHS + 1,
        u128::MAX / 2,
        u128::MAX - 1,
        u128::MAX,
    ];
    for &v in &fee_boundaries {
        let res = check_tlc_fee_proportional_millionths(v);
        assert_eq!(
            res.is_ok(),
            v <= u64::MAX as u128,
            "tlc_fee_proportional_millionths={v} mismatch"
        );
    }

    // 2. Fuzz check_tlc_fee_proportional_millionths & calculate_tlc_forward_fee & calculate_fee_with_base
    for _ in 0..1_024 {
        let fee_rate = pick_extreme_u128(&mut rng);
        let amount = pick_extreme_u128(&mut rng);
        let base = if rng.random_bool(0.1) {
            0
        } else {
            pick_extreme_u128(&mut rng)
        };

        assert_eq!(
            check_tlc_fee_proportional_millionths(fee_rate).is_ok(),
            fee_rate <= u64::MAX as u128
        );

        let fwd = calculate_tlc_forward_fee(amount, fee_rate);
        if amount.checked_mul(fee_rate).is_none() {
            assert!(fwd.is_err(), "overflowing product must be rejected");
        } else if let Ok(fee) = fwd {
            let product = amount * fee_rate;
            assert!(fee.saturating_mul(1_000_000) >= product);
            if fee > 0 {
                assert!((fee - 1).saturating_mul(1_000_000) < product);
            }
        }

        let custom = calculate_fee_with_base(amount, fee_rate, base);
        if base == 0 || amount.checked_mul(fee_rate).is_none() {
            assert!(custom.is_err());
        } else {
            let expected = (amount * fee_rate).div_ceil(base);
            assert_eq!(custom.unwrap(), expected);
        }
    }

    // 3. Fuzz check_open_channel_parameters & check_tlc_delta_with_epochs & fee calculations
    let valid_epoch = EpochNumberWithFraction::new(MIN_COMMITMENT_DELAY_EPOCHS, 0, 1).full_value();
    let min_local_reserved = occupied_capacity(&Script::default(), &None)
        .unwrap()
        .as_u64()
        + DEFAULT_MIN_SHUTDOWN_FEE;

    for iter in 0..1_024 {
        let udt_script = if rng.random_bool(0.8) {
            None
        } else {
            // Unregistered UDT script must always be rejected by check_udt_script.
            Some(det_udt_script(rng.random_range(1..=4)))
        };
        let shutdown_script = pick_fuzz_script(&mut rng);
        let reserved_ckb_amount = pick_extreme_u64(&mut rng);
        let funding_fee_rate = pick_extreme_u64(&mut rng);
        let commitment_fee_rate = pick_extreme_u64(&mut rng);
        let commitment_delay_epoch = pick_extreme_epoch(&mut rng);
        let max_tlc_number_in_flight = pick_extreme_u64(&mut rng);

        let res = check_open_channel_parameters(
            &udt_script,
            &shutdown_script,
            reserved_ckb_amount,
            funding_fee_rate,
            commitment_fee_rate,
            commitment_delay_epoch,
            max_tlc_number_in_flight,
        );

        // Strict rejection invariants
        if udt_script.is_some() {
            assert!(res.is_err(), "iter={iter}: unregistered UDT must fail");
        }
        if !(DEFAULT_FEE_RATE..=MAX_FUNDING_FEE_RATE).contains(&funding_fee_rate) {
            assert!(
                res.is_err(),
                "iter={iter}: out-of-range funding_fee_rate={funding_fee_rate} must fail"
            );
        }
        if !(DEFAULT_COMMITMENT_FEE_RATE..=MAX_COMMITMENT_FEE_RATE).contains(&commitment_fee_rate) {
            assert!(
                res.is_err(),
                "iter={iter}: out-of-range commitment_fee_rate={commitment_fee_rate} must fail"
            );
        }
        if max_tlc_number_in_flight > MAX_TLC_NUMBER_IN_FLIGHT {
            assert!(
                res.is_err(),
                "iter={iter}: excessive max_tlc_number_in_flight={max_tlc_number_in_flight} must fail"
            );
        }
        if udt_script.is_none()
            && reserved_ckb_amount
                .checked_add(min_local_reserved)
                .is_none()
        {
            assert!(
                res.is_err(),
                "iter={iter}: overflowing reserved_ckb_amount={reserved_ckb_amount} must fail"
            );
        }
        let parsed_epoch =
            EpochNumberWithFraction::from_full_value_unchecked(commitment_delay_epoch);
        let min_e = EpochNumberWithFraction::new(MIN_COMMITMENT_DELAY_EPOCHS, 0, 1);
        let max_e = EpochNumberWithFraction::new(MAX_COMMITMENT_DELAY_EPOCHS, 0, 1);
        if !parsed_epoch.is_well_formed() || parsed_epoch < min_e || parsed_epoch > max_e {
            assert!(
                res.is_err(),
                "iter={iter}: invalid commitment_delay_epoch={commitment_delay_epoch} must fail"
            );
        }

        // Also fuzz check_tlc_delta_with_epochs & checked fee calculators (must never panic).
        let delta = match rng.random_range(0..8) {
            0 => 0,
            1 => 1,
            2 => MIN_TLC_EXPIRY_DELTA.saturating_sub(1),
            3 => MIN_TLC_EXPIRY_DELTA,
            4 => MAX_PAYMENT_TLC_EXPIRY_LIMIT,
            5 => MAX_PAYMENT_TLC_EXPIRY_LIMIT + 1,
            6 => u64::MAX,
            _ => rng.random(),
        };
        let delta_res = check_tlc_delta_with_epochs(delta, commitment_delay_epoch);
        if !(MIN_TLC_EXPIRY_DELTA..=MAX_PAYMENT_TLC_EXPIRY_LIMIT).contains(&delta)
            || (parsed_epoch.is_well_formed()
                && parsed_epoch >= min_e
                && parsed_epoch <= max_e
                && delta < tlc_expiry_delay(&parsed_epoch))
        {
            assert!(delta_res.is_err());
        }

        let _ = checked_calculate_commitment_tx_fee(commitment_fee_rate, &None);
        let _ = checked_calculate_shutdown_tx_fee(
            funding_fee_rate,
            &None,
            (shutdown_script.clone(), Script::default()),
        );
        let _ = check_commitment_reserved_fee(commitment_fee_rate, &None, reserved_ckb_amount);
    }

    // Dedicated oversized-script boundary check (64KB args, must never panic).
    let huge_script = Script::new_builder()
        .args(vec![0xCDu8; 65_536].pack())
        .build();
    let _ = check_open_channel_parameters(
        &None,
        &huge_script,
        1_000_000,
        DEFAULT_FEE_RATE,
        DEFAULT_COMMITMENT_FEE_RATE,
        valid_epoch,
        MAX_TLC_NUMBER_IN_FLIGHT,
    );
    let _ = checked_calculate_shutdown_tx_fee(u64::MAX, &None, (huge_script, Script::default()));

    // Confirm valid boundary passes cleanly (anti-tautology sanity check)
    let valid_reserved = 200_000_000_000u64;
    check_open_channel_parameters(
        &None,
        &Script::default(),
        valid_reserved,
        MAX_FUNDING_FEE_RATE,
        MAX_COMMITMENT_FEE_RATE,
        valid_epoch,
        MAX_TLC_NUMBER_IN_FLIGHT,
    )
    .expect("valid max-boundary open channel parameters must be accepted");
}

#[test]
fn fuzz_channel_actor_state_policy_and_accept_boundaries() {
    let mut rng = StdRng::seed_from_u64(0xACCE_9700);
    let tpl = ChannelTemplate::new([41u8; 32], [42u8; 32]);

    for iter in 0..1_024 {
        let local_amount = pick_extreme_u128(&mut rng);
        let remote_amount = pick_extreme_u128(&mut rng);
        let local_reserved = pick_extreme_u64(&mut rng);
        let remote_reserved = pick_extreme_u64(&mut rng);
        let commitment_fee_rate = pick_extreme_u64(&mut rng);
        let local_max_tlc = pick_extreme_u64(&mut rng);
        let remote_max_tlc = pick_extreme_u64(&mut rng);
        let udt_script = if rng.random_bool(0.5) {
            None
        } else {
            Some(pick_fuzz_script(&mut rng))
        };
        let local_shutdown = pick_fuzz_script(&mut rng);
        let remote_shutdown = pick_fuzz_script(&mut rng);

        let res = ChannelActorState::check_accept_channel_parameters_for_values(
            local_amount,
            remote_amount,
            local_reserved,
            remote_reserved,
            commitment_fee_rate,
            &udt_script,
            &local_shutdown,
            &remote_shutdown,
            local_max_tlc,
            remote_max_tlc,
        );

        // Strict rejection invariants
        if local_max_tlc > MAX_TLC_NUMBER_IN_FLIGHT || remote_max_tlc > MAX_TLC_NUMBER_IN_FLIGHT {
            assert!(
                res.is_err(),
                "iter={iter}: max_tlc_number_in_flight exceeded"
            );
        }
        if local_reserved.checked_add(remote_reserved).is_none() {
            assert!(
                res.is_err(),
                "iter={iter}: reserved CKB sum overflow must fail"
            );
        }
        if local_amount.checked_add(remote_amount).is_none() {
            assert!(
                res.is_err(),
                "iter={iter}: funding amount sum overflow must fail"
            );
        }
        if udt_script.is_none() {
            if let (Some(total_funding), Some(total_reserved)) = (
                local_amount.checked_add(remote_amount),
                local_reserved.checked_add(remote_reserved),
            ) {
                if total_funding.saturating_add(u128::from(total_reserved)) > u128::from(u64::MAX) {
                    assert!(
                        res.is_err(),
                        "iter={iter}: CKB total funding + reserved > u64::MAX must fail"
                    );
                }
            }
        }
        if local_shutdown.hash_type().as_slice() == [99u8]
            || remote_shutdown.hash_type().as_slice() == [99u8]
            || udt_script
                .as_ref()
                .is_some_and(|s| s.hash_type().as_slice() == [99u8])
        {
            assert!(
                res.is_err(),
                "iter={iter}: invalid script hash_type must fail"
            );
        }

        // ChannelActorState policy update & liquid capacity boundaries
        let fee_prop = pick_extreme_u128(&mut rng);
        let tlc_min_val = pick_extreme_u128(&mut rng);
        let mut state = tpl.build(
            det_hash(&mut rng),
            ChannelState::ChannelReady,
            None,
            vec![],
            VecDeque::new(),
        );
        state.core.to_local_amount = local_amount;
        state.core.to_remote_amount = remote_amount;
        state.core.local_tlc_info.tlc_fee_proportional_millionths = fee_prop;
        state.core.local_tlc_info.tlc_minimum_value = tlc_min_val;

        let cap = state.checked_liquid_capacity();
        assert_eq!(
            cap.ok(),
            local_amount.checked_add(remote_amount),
            "iter={iter}: checked_liquid_capacity mismatch"
        );

        let update_info = ChannelUpdateInfo::from(&state.core.local_tlc_info);
        if check_tlc_fee_proportional_millionths(fee_prop).is_ok() {
            assert_eq!(
                u128::from(update_info.fee_rate),
                fee_prop,
                "iter={iter}: valid fee_rate must roundtrip losslessly into ChannelUpdateInfo"
            );
        } else {
            assert_eq!(
                update_info.fee_rate,
                u64::MAX,
                "iter={iter}: unrepresentable fee_rate must saturate without panicking"
            );
        }
    }
}

// ============================================================================
// Pillar 3.3: CchOrderStateMachine Stateful Fuzzer
// ============================================================================

#[cfg(not(target_arch = "wasm32"))]
mod cch_fuzz {
    use super::*;
    use crate::cch::{CchOrderEvent, CchOrderStateMachine};
    use fiber_types::{CchInvoice, CchOrder, CchOrderStatus, PaymentStatus};

    const SAMPLE_BTC_INVOICE: &str = "lnbc1pvjluezsp5zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zygspp5qqqsyqcyq5rqwzqfqqqsyqcyq5rqwzqfqqqsyqcyq5rqwzqfqypqdpl2pkx2ctnv5sxxmmwwd5kgetjypeh2ursdae8g6twvus8g6rfwvs8qun0dfjkxaq9qrsgq357wnc5r2ueh7ck6q93dj32dlqnls087fxdwk8qakdyafkq3yap9us6v52vjjsrvywa6rt52cm9r9zqt8r2t7mlcwspyetp5h2tztugp9lfyql";

    #[derive(Clone)]
    enum FuzzCchStep {
        Event(CchOrderEvent),
        OrderExpired { now: u64, reason: String },
    }

    fn status_rank(status: CchOrderStatus) -> u8 {
        match status {
            CchOrderStatus::Pending => 0,
            CchOrderStatus::IncomingAccepted => 1,
            CchOrderStatus::OutgoingInFlight => 2,
            CchOrderStatus::OutgoingSuccess => 3,
            CchOrderStatus::Success => 4,
            CchOrderStatus::Failed => 5,
        }
    }

    fn make_cch_order(
        rng: &mut StdRng,
        is_receive_btc: bool,
        payment_hash: Hash256,
        btc_invoice: &lightning_invoice::Bolt11Invoice,
    ) -> CchOrder {
        let incoming_invoice = if is_receive_btc {
            CchInvoice::Lightning(btc_invoice.clone())
        } else {
            let fiber_invoice = build_fuzz_invoice(
                rng,
                payment_hash,
                Some(100_000),
                false,
                None,
                HashAlgorithm::Sha256,
            );
            CchInvoice::Fiber(fiber_invoice)
        };

        let created_at = match rng.random_range(0..10) {
            0 => u64::MAX - 10,
            _ => 1_700_000_000,
        };
        let expiry_delta_seconds = match rng.random_range(0..10) {
            0 => 0,
            1 => u64::MAX,
            _ => 3_600,
        };

        CchOrder {
            created_at,
            expiry_delta_seconds,
            wrapped_btc_type_script: ckb_jsonrpc_types::Script {
                code_hash: Default::default(),
                hash_type: ckb_jsonrpc_types::ScriptHashType::Data,
                args: Default::default(),
            },
            outgoing_pay_req: SAMPLE_BTC_INVOICE.to_string(),
            incoming_invoice,
            payment_hash,
            payment_preimage: None,
            amount_sats: 100_000,
            fee_sats: 100,
            status: CchOrderStatus::Pending,
            failure_reason: None,
        }
    }

    fn random_cch_step(
        rng: &mut StdRng,
        valid_preimage: Hash256,
        wrong_preimage: Hash256,
        order: &CchOrder,
        history: &[FuzzCchStep],
    ) -> FuzzCchStep {
        // 20% replay an earlier step (duplicates / out-of-order replays)
        if !history.is_empty() && rng.random_bool(0.2) {
            let idx = rng.random_range(0..history.len());
            return history[idx].clone();
        }

        match rng.random_range(0..12) {
            0..=5 => {
                let status = match rng.random_range(0..8) {
                    0 => CkbInvoiceStatus::Open,
                    1..=3 => CkbInvoiceStatus::Received,
                    4 => CkbInvoiceStatus::Cancelled,
                    5 => CkbInvoiceStatus::Expired,
                    _ => CkbInvoiceStatus::Paid,
                };
                let failure_reason = if rng.random_bool(0.5) {
                    Some(format!("invoice-reason-{}", rng.random_range(0..5)))
                } else {
                    None
                };
                FuzzCchStep::Event(CchOrderEvent::IncomingInvoiceChanged {
                    status,
                    failure_reason,
                })
            }
            6..=10 => {
                let status = match rng.random_range(0..7) {
                    0 => PaymentStatus::Created,
                    1..=2 => PaymentStatus::Inflight,
                    3..=5 => PaymentStatus::Success,
                    _ => PaymentStatus::Failed,
                };
                let payment_preimage = match rng.random_range(0..5) {
                    0 => None,
                    1 => Some(wrong_preimage),
                    _ => Some(valid_preimage),
                };
                let failure_reason = if rng.random_bool(0.5) {
                    Some(format!("payment-reason-{}", rng.random_range(0..5)))
                } else {
                    None
                };
                FuzzCchStep::Event(CchOrderEvent::OutgoingPaymentChanged {
                    status,
                    payment_preimage,
                    failure_reason,
                })
            }
            _ => {
                let expiry = order.created_at.saturating_add(order.expiry_delta_seconds);
                let now = match rng.random_range(0..4) {
                    0 => expiry.saturating_sub(1),
                    1 => expiry,
                    2 => expiry.saturating_add(1),
                    _ => u64::MAX,
                };
                FuzzCchStep::OrderExpired {
                    now,
                    reason: format!("expired-at-{now}"),
                }
            }
        }
    }

    fn assert_cch_invariants(order: &CchOrder, valid_preimage: Hash256, ctx: &str) {
        if let Some(preimage) = order.payment_preimage {
            let computed = HashAlgorithm::Sha256.hash(preimage);
            assert_eq!(
                computed.as_slice(),
                order.payment_hash.as_ref(),
                "{ctx}: stored payment_preimage does not hash to payment_hash"
            );
            assert_eq!(
                preimage, valid_preimage,
                "{ctx}: unexpected preimage stored"
            );
        }

        match order.status {
            CchOrderStatus::OutgoingSuccess | CchOrderStatus::Success => {
                assert_eq!(
                    order.payment_preimage,
                    Some(valid_preimage),
                    "{ctx}: {:?} must have valid payment_preimage",
                    order.status
                );
                assert!(
                    order.failure_reason.is_none(),
                    "{ctx}: {:?} must not have failure_reason",
                    order.status
                );
            }
            CchOrderStatus::Failed => {
                assert!(
                    order
                        .failure_reason
                        .as_deref()
                        .is_some_and(|r| !r.is_empty()),
                    "{ctx}: Failed order must have non-empty failure_reason"
                );
            }
            CchOrderStatus::Pending
            | CchOrderStatus::IncomingAccepted
            | CchOrderStatus::OutgoingInFlight => {
                assert!(
                    order.failure_reason.is_none(),
                    "{ctx}: non-Failed status {:?} must not have failure_reason",
                    order.status
                );
            }
        }
    }

    #[test]
    fn fuzz_cch_order_state_machine_both_directions() {
        let btc_invoice: lightning_invoice::Bolt11Invoice = SAMPLE_BTC_INVOICE
            .parse()
            .expect("parse sample bolt11 invoice");

        let mut reached_success = 0usize;
        let mut reached_failed = 0usize;

        for seed in 0u64..600 {
            for is_receive_btc in [true, false] {
                let mut rng = StdRng::seed_from_u64(
                    0xCC40_0000u64
                        .wrapping_add(seed * 2)
                        .wrapping_add(u64::from(is_receive_btc)),
                );
                let valid_preimage = det_hash(&mut rng);
                let mut wrong_preimage = det_hash(&mut rng);
                if wrong_preimage == valid_preimage {
                    let mut b: [u8; 32] = wrong_preimage.into();
                    b[0] ^= 0xFF;
                    wrong_preimage = Hash256::from(b);
                }
                let payment_hash = Hash256::from(HashAlgorithm::Sha256.hash(valid_preimage));
                let mut order =
                    make_cch_order(&mut rng, is_receive_btc, payment_hash, &btc_invoice);

                let mut history: Vec<FuzzCchStep> = Vec::new();
                let num_steps = rng.random_range(25..=50);

                for step_idx in 0..num_steps {
                    let step =
                        random_cch_step(&mut rng, valid_preimage, wrong_preimage, &order, &history);
                    history.push(step.clone());

                    let before_status = order.status;
                    let before_preimage = order.payment_preimage;
                    let before_failure = order.failure_reason.clone();
                    let was_final = order.is_final();
                    let ctx = format!(
                        "seed={seed} dir={} step={step_idx} before={before_status:?}",
                        if is_receive_btc {
                            "ReceiveBTC"
                        } else {
                            "SendBTC"
                        }
                    );

                    match step {
                        FuzzCchStep::Event(event) => {
                            let res = CchOrderStateMachine::apply(&mut order, event.clone());

                            match &res {
                                Ok(Some(new_status)) => {
                                    assert!(!was_final, "{ctx}: terminal state must be absorbing");
                                    assert_eq!(order.status, *new_status);
                                    assert_ne!(before_status, *new_status);
                                    assert!(
                                        status_rank(*new_status) > status_rank(before_status),
                                        "{ctx}: status regressed from {before_status:?} to {new_status:?}"
                                    );
                                    assert!(
                                        !(before_status == CchOrderStatus::OutgoingSuccess
                                            && *new_status == CchOrderStatus::Failed),
                                        "{ctx}: OutgoingSuccess must never transition to Failed"
                                    );
                                }
                                Ok(None) => {
                                    assert_eq!(
                                        order.status, before_status,
                                        "{ctx}: Ok(None) changed status"
                                    );
                                    assert_eq!(
                                        order.payment_preimage, before_preimage,
                                        "{ctx}: Ok(None) changed preimage"
                                    );
                                    assert_eq!(
                                        order.failure_reason, before_failure,
                                        "{ctx}: Ok(None) changed failure_reason"
                                    );
                                }
                                Err(_) => {
                                    // Atomicity on error: no state mutation allowed
                                    assert_eq!(
                                        order.status, before_status,
                                        "{ctx}: Err mutated status"
                                    );
                                    assert_eq!(
                                        order.payment_preimage, before_preimage,
                                        "{ctx}: Err mutated preimage"
                                    );
                                    assert_eq!(
                                        order.failure_reason, before_failure,
                                        "{ctx}: Err mutated failure_reason"
                                    );
                                }
                            }

                            // Replay idempotency: immediately replaying any Ok event must be a no-op
                            if res.is_ok() {
                                let snap_status = order.status;
                                let snap_preimage = order.payment_preimage;
                                let snap_failure = order.failure_reason.clone();
                                let replay = CchOrderStateMachine::apply(&mut order, event);
                                assert_eq!(
                                    replay.ok(),
                                    Some(None),
                                    "{ctx}: replaying an Ok event must return Ok(None)"
                                );
                                assert_eq!(order.status, snap_status);
                                assert_eq!(order.payment_preimage, snap_preimage);
                                assert_eq!(order.failure_reason, snap_failure);
                            }
                        }
                        FuzzCchStep::OrderExpired { now, reason } => {
                            let expired = order.update_if_expired_with_reason(now, &reason);
                            if before_status != CchOrderStatus::Pending {
                                assert!(
                                    !expired,
                                    "{ctx}: update_if_expired must only expire Pending orders"
                                );
                                assert_eq!(order.status, before_status);
                                assert_eq!(order.failure_reason, before_failure);
                            } else if expired {
                                assert_eq!(order.status, CchOrderStatus::Failed);
                                assert!(order.failure_reason.is_some());
                                // Replaying expiry on Failed must be a no-op
                                assert!(!order.update_if_expired_with_reason(now, "second"));
                                assert_eq!(order.status, CchOrderStatus::Failed);
                            }
                        }
                    }

                    // Preimage is monotonic: once set, never cleared or overwritten.
                    if before_preimage.is_some() {
                        assert_eq!(
                            order.payment_preimage, before_preimage,
                            "{ctx}: preimage was cleared or modified"
                        );
                    }
                    // Failure reason is monotonic: once Failed, never cleared or overwritten.
                    if before_status == CchOrderStatus::Failed {
                        assert_eq!(
                            order.failure_reason, before_failure,
                            "{ctx}: failure_reason was cleared or modified after Failed"
                        );
                    }

                    assert_cch_invariants(&order, valid_preimage, &ctx);
                }

                // Exhaustive post-terminal absorption check whenever an order reached a terminal state
                if order.is_final() {
                    if order.status == CchOrderStatus::Success {
                        reached_success += 1;
                    } else {
                        reached_failed += 1;
                    }
                    let final_status = order.status;
                    let final_preimage = order.payment_preimage;
                    let final_failure = order.failure_reason.clone();

                    for inv_status in [
                        CkbInvoiceStatus::Open,
                        CkbInvoiceStatus::Received,
                        CkbInvoiceStatus::Cancelled,
                        CkbInvoiceStatus::Expired,
                        CkbInvoiceStatus::Paid,
                    ] {
                        let res = CchOrderStateMachine::apply(
                            &mut order,
                            CchOrderEvent::IncomingInvoiceChanged {
                                status: inv_status,
                                failure_reason: Some("post-terminal".to_string()),
                            },
                        );
                        assert!(
                            !matches!(res, Ok(Some(_))),
                            "seed={seed}: terminal {final_status:?} transitioned on {inv_status:?}"
                        );
                        assert_eq!(order.status, final_status);
                        assert_eq!(order.payment_preimage, final_preimage);
                        assert_eq!(order.failure_reason, final_failure);
                    }

                    for pay_status in [
                        PaymentStatus::Created,
                        PaymentStatus::Inflight,
                        PaymentStatus::Success,
                        PaymentStatus::Failed,
                    ] {
                        let res = CchOrderStateMachine::apply(
                            &mut order,
                            CchOrderEvent::OutgoingPaymentChanged {
                                status: pay_status,
                                payment_preimage: Some(valid_preimage),
                                failure_reason: Some("post-terminal".to_string()),
                            },
                        );
                        assert!(
                            !matches!(res, Ok(Some(_))),
                            "seed={seed}: terminal {final_status:?} transitioned on {pay_status:?}"
                        );
                        assert_eq!(order.status, final_status);
                        assert_eq!(order.payment_preimage, final_preimage);
                        assert_eq!(order.failure_reason, final_failure);
                    }

                    assert!(!order.update_if_expired(u64::MAX));
                    assert_eq!(order.status, final_status);
                    assert_eq!(order.failure_reason, final_failure);
                }
            }
        }

        // Ensure the fuzzer actually explored both terminal outcomes extensively.
        assert!(
            reached_success > 100,
            "expected >100 orders to reach Success, got {reached_success}"
        );
        assert!(
            reached_failed > 100,
            "expected >100 orders to reach Failed, got {reached_failed}"
        );
    }
}
