//! Tests for SettleTlcSetCommand

use crate::fiber::channel::{
    has_pending_tlc_for_payment_hash, ChannelActorState, ChannelActorStateStore,
};
use crate::fiber::onchain_tlc_reconcile::OnChainTlcSettlement;
use crate::fiber::settle_tlc_set_command::{
    expire_received_invoice_if_unfulfillable_with_options,
    is_unresolved_onchain_tlc_claimable_with_interval, onchain_tlc_claim_safety_margin_ms,
    reconcile_received_invoices_expiry_with_options, SettleOnChainFulfilledInvoiceCommand,
    SettleTlcOptions, SettleTlcSetCommand, TlcSettlement, DEFAULT_WATCHTOWER_CHECK_INTERVAL_SECS,
};
use crate::fiber::types::{Hash256, HoldTlc, Pubkey, RemoveTlcReason};
use crate::gen_rand_sha256_hash;
use crate::invoice::{CkbInvoice, CkbInvoiceStatus, Currency, InvoiceBuilder, InvoiceError};
use crate::invoice::{InvoiceStore, PreimageStore};
use crate::now_timestamp_as_millis_u64;
use crate::tests::gen_utils::gen_rand_fiber_public_key;
use crate::time::SystemTime;
use ckb_types::packed::{OutPoint, Script};
use fiber_sphinx::OnionErrorPacket;
use fiber_types::{
    AppliedFlags, ChannelActorData, ChannelState, ChannelTlcInfo, CommitmentNumbers,
    InMemorySigner, PaymentCustomRecords, ShutdownSettlementRecord, TLCId, TlcInfo, TlcState,
    TlcStatus,
};
use fiber_types::{ChannelConstraints, InboundTlcStatus};
use fiber_types::{HashAlgorithm, RemoveTlcFulfill, TlcErr, TlcErrorCode};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};

const TEST_SHARED_SECRET: [u8; 32] = [42u8; 32];

fn default_settle_tlc_options() -> SettleTlcOptions {
    SettleTlcOptions {
        in_flight_fails: HashSet::new(),
        in_flight_fulfills: HashSet::new(),
        watchtower_check_interval_secs: DEFAULT_WATCHTOWER_CHECK_INTERVAL_SECS,
    }
}

fn onchain_tlc_claim_safety_margin_default_ms() -> u64 {
    onchain_tlc_claim_safety_margin_ms(DEFAULT_WATCHTOWER_CHECK_INTERVAL_SECS)
}

fn is_unresolved_onchain_tlc_claimable(tlc_expiry_ms: u64, now_ms: u64) -> bool {
    is_unresolved_onchain_tlc_claimable_with_interval(
        tlc_expiry_ms,
        now_ms,
        DEFAULT_WATCHTOWER_CHECK_INTERVAL_SECS,
    )
}

fn expire_received_invoice_if_unfulfillable<S>(store: &S, payment_hash: Hash256) -> bool
where
    S: InvoiceStore + PreimageStore + ChannelActorStateStore,
{
    expire_received_invoice_if_unfulfillable_with_options(
        store,
        payment_hash,
        &default_settle_tlc_options(),
    )
}

fn reconcile_received_invoices_expiry<S>(store: &S) -> Vec<Hash256>
where
    S: InvoiceStore + PreimageStore + ChannelActorStateStore,
{
    reconcile_received_invoices_expiry_with_options(store, &default_settle_tlc_options())
}

impl<'s, S> SettleTlcSetCommand<'s, S>
where
    S: PreimageStore + InvoiceStore + ChannelActorStateStore,
{
    fn new(payment_hash: Hash256, channel_tlc_ids: Vec<(Hash256, u64)>, store: &'s S) -> Self {
        if channel_tlc_ids.is_empty() {
            Self::new_hold_tlc_set(payment_hash, store)
        } else {
            Self::new_immediate_tlc_set(payment_hash, channel_tlc_ids, store)
        }
    }

    fn new_immediate_tlc_set(
        payment_hash: Hash256,
        channel_tlc_ids: Vec<(Hash256, u64)>,
        store: &'s S,
    ) -> Self {
        Self::new_immediate_tlc_set_with_options(
            payment_hash,
            channel_tlc_ids,
            store,
            default_settle_tlc_options(),
        )
    }

    fn new_hold_tlc_set(payment_hash: Hash256, store: &'s S) -> Self {
        Self::new_hold_tlc_set_with_options(
            payment_hash,
            store,
            false,
            default_settle_tlc_options(),
        )
    }

    fn new_received_hold_tlc_set(payment_hash: Hash256, store: &'s S) -> Self {
        Self::new_hold_tlc_set_with_options(payment_hash, store, true, default_settle_tlc_options())
    }
}

/// Mock store for testing that implements PreimageStore, InvoiceStore, and ChannelActorStateStore
pub(crate) struct MockStore {
    invoices: RefCell<HashMap<Hash256, CkbInvoice>>,
    invoice_statuses: RefCell<HashMap<Hash256, CkbInvoiceStatus>>,
    preimages: RefCell<HashMap<Hash256, Hash256>>,
    hold_tlcs: RefCell<HashMap<Hash256, Vec<HoldTlc>>>,
    channel_states: RefCell<HashMap<Hash256, ChannelActorState>>,
    pub(crate) channel_state_writes: Cell<usize>,
    pub(crate) preimage_removal_writes: RefCell<Vec<usize>>,
    pub(crate) onchain_settlements: RefCell<HashMap<(Hash256, TLCId), OnChainTlcSettlement>>,
    pub(crate) shutdown_settlements: RefCell<HashMap<Hash256, ShutdownSettlementRecord>>,
    pub(crate) watch_channels: RefCell<HashMap<Hash256, fiber_types::ChannelData>>,
}

impl MockStore {
    /// Test doubles keep the whole state in memory, so seeding an already
    /// established channel needs no separate fixed-field record.
    pub(crate) fn insert_channel_actor_state_for_test(&self, state: ChannelActorState) {
        self.insert_channel_actor_state(state);
    }

    pub(crate) fn new() -> Self {
        Self {
            invoices: RefCell::new(HashMap::new()),
            invoice_statuses: RefCell::new(HashMap::new()),
            preimages: RefCell::new(HashMap::new()),
            hold_tlcs: RefCell::new(HashMap::new()),
            channel_states: RefCell::new(HashMap::new()),
            channel_state_writes: Cell::new(0),
            preimage_removal_writes: RefCell::new(Vec::new()),
            onchain_settlements: RefCell::new(HashMap::new()),
            shutdown_settlements: RefCell::new(HashMap::new()),
            watch_channels: RefCell::new(HashMap::new()),
        }
    }

    fn with_hold_tlc(self, payment_hash: Hash256, channel_id: Hash256, tlc_id: u64) -> Self {
        self.hold_tlcs
            .borrow_mut()
            .entry(payment_hash)
            .or_default()
            .push(HoldTlc {
                channel_id,
                tlc_id,
                hold_expire_at: 0,
            });
        self
    }

    fn with_invoice(self, invoice: CkbInvoice, status: CkbInvoiceStatus) -> Self {
        let payment_hash = *invoice.payment_hash();
        self.invoices.borrow_mut().insert(payment_hash, invoice);
        self.invoice_statuses
            .borrow_mut()
            .insert(payment_hash, status);
        self
    }

    pub(crate) fn with_preimage(self, payment_hash: Hash256, preimage: Hash256) -> Self {
        self.preimages.borrow_mut().insert(payment_hash, preimage);
        self
    }

    fn with_channel_state(self, state: ChannelActorState) -> Self {
        let channel_id = state.id;
        self.channel_states.borrow_mut().insert(channel_id, state);
        self
    }

    pub(crate) fn with_onchain_settlement(
        self,
        channel_id: Hash256,
        tlc_id: TLCId,
        settlement: OnChainTlcSettlement,
    ) -> Self {
        self.onchain_settlements
            .borrow_mut()
            .insert((channel_id, tlc_id), settlement);
        self
    }

    pub(crate) fn with_onchain_settled(
        self,
        channel_id: Hash256,
        tlc_id: TLCId,
        payment_hash: Hash256,
        hash_algorithm: HashAlgorithm,
    ) -> Self {
        self.with_onchain_settlement(
            channel_id,
            tlc_id,
            OnChainTlcSettlement {
                payment_hash,
                hash_algorithm,
                preimage: None,
                tx_hash: gen_rand_sha256_hash(),
                tlc_index: 0,
            },
        )
    }

    pub(crate) fn with_onchain_preimage(
        self,
        channel_id: Hash256,
        tlc_id: TLCId,
        payment_hash: Hash256,
        hash_algorithm: HashAlgorithm,
        preimage: Hash256,
    ) -> Self {
        self.with_onchain_settlement(
            channel_id,
            tlc_id,
            OnChainTlcSettlement {
                payment_hash,
                hash_algorithm,
                preimage: Some(preimage),
                tx_hash: gen_rand_sha256_hash(),
                tlc_index: 0,
            },
        )
    }

    #[allow(dead_code)]
    pub(crate) fn with_shutdown_settlement(
        self,
        channel_id: Hash256,
        record: ShutdownSettlementRecord,
    ) -> Self {
        self.shutdown_settlements
            .borrow_mut()
            .insert(channel_id, record);
        self
    }

    #[allow(dead_code)]
    pub(crate) fn with_watch_channel(self, channel: fiber_types::ChannelData) -> Self {
        self.watch_channels
            .borrow_mut()
            .insert(channel.channel_id, channel);
        self
    }
}

impl InvoiceStore for MockStore {
    fn get_invoice(&self, id: &Hash256) -> Option<CkbInvoice> {
        self.invoices.borrow().get(id).cloned()
    }

    fn get_invoices_with_limit(
        &self,
        limit: usize,
        after: Option<Hash256>,
    ) -> Result<Vec<(CkbInvoice, CkbInvoiceStatus)>, InvoiceError> {
        let invoices = self.invoices.borrow();
        let mut hashes: Vec<_> = invoices
            .keys()
            .filter(|hash| after.as_ref().is_none_or(|a| *hash > a))
            .collect();
        hashes.sort_unstable();
        Ok(hashes
            .into_iter()
            .take(limit)
            .map(|hash| (invoices[hash].clone(), self.invoice_statuses.borrow()[hash]))
            .collect())
    }

    fn insert_invoice(
        &self,
        invoice: CkbInvoice,
        _preimage: Option<Hash256>,
    ) -> Result<(), InvoiceError> {
        let payment_hash = *invoice.payment_hash();
        self.invoices.borrow_mut().insert(payment_hash, invoice);
        self.invoice_statuses
            .borrow_mut()
            .insert(payment_hash, CkbInvoiceStatus::Open);
        Ok(())
    }

    fn update_invoice_status(
        &self,
        id: &Hash256,
        status: CkbInvoiceStatus,
    ) -> Result<(), InvoiceError> {
        self.invoice_statuses.borrow_mut().insert(*id, status);
        Ok(())
    }

    fn get_invoice_status(&self, id: &Hash256) -> Option<CkbInvoiceStatus> {
        self.invoice_statuses.borrow().get(id).cloned()
    }

    fn expire_received_invoice_if_unsettled(&self, id: &Hash256) -> Result<bool, InvoiceError> {
        if self.get_invoice_status(id) != Some(CkbInvoiceStatus::Received)
            || self.preimages.borrow().contains_key(id)
        {
            return Ok(false);
        }
        self.invoice_statuses
            .borrow_mut()
            .insert(*id, CkbInvoiceStatus::Expired);
        Ok(true)
    }

    fn list_received_invoice_hashes(&self) -> Vec<Hash256> {
        let mut hashes: Vec<Hash256> = self
            .invoice_statuses
            .borrow()
            .iter()
            .filter_map(|(hash, status)| (*status == CkbInvoiceStatus::Received).then_some(*hash))
            .collect();
        hashes.sort_unstable();
        hashes
    }
}

impl PreimageStore for MockStore {
    fn insert_preimage(&self, payment_hash: Hash256, preimage: Hash256) {
        self.preimages.borrow_mut().insert(payment_hash, preimage);
    }

    fn remove_preimage(&self, payment_hash: &Hash256) {
        self.preimage_removal_writes
            .borrow_mut()
            .push(self.channel_state_writes.get());
        self.preimages.borrow_mut().remove(payment_hash);
    }

    fn get_preimage(&self, payment_hash: &Hash256) -> Option<Hash256> {
        self.preimages.borrow().get(payment_hash).cloned()
    }
}

impl ChannelActorStateStore for MockStore {
    fn get_ordinary_trampoline_context(
        &self,
        _payment_hash: Hash256,
    ) -> Option<fiber_types::TrampolineContext> {
        None
    }

    fn trampoline_payment_session_for_tlc(
        &self,
        _payment_hash: Hash256,
        _channel_id: Hash256,
        _tlc_id: u64,
    ) -> Option<crate::fiber_types::PaymentSessionKey> {
        None
    }

    fn get_channel_actor_state(&self, id: &Hash256) -> Option<ChannelActorState> {
        self.channel_states.borrow().get(id).cloned()
    }

    fn insert_channel_actor_state(&self, state: ChannelActorState) {
        self.channel_state_writes
            .set(self.channel_state_writes.get() + 1);
        let channel_id = state.id;
        for pending in &state.pending_notify_settle_tlcs {
            if !pending.pending_notify_should_hold() {
                continue;
            }
            let removed_in_turn = state
                .pending_removed_hold_tlcs
                .iter()
                .any(|(hash, id)| *hash == pending.payment_hash && *id == pending.tlc_id);
            let already_removed = state
                .get_received_tlc(TLCId::Received(pending.tlc_id))
                .is_none_or(|tlc| tlc.removed_reason.is_some());
            if removed_in_turn || already_removed {
                continue;
            }
            self.insert_payment_hold_tlc(
                pending.payment_hash,
                HoldTlc {
                    channel_id,
                    tlc_id: pending.tlc_id,
                    hold_expire_at: pending.hold_expire_at.unwrap_or_default(),
                },
            );
        }
        for (payment_hash, tlc_id) in &state.pending_removed_hold_tlcs {
            self.remove_payment_hold_tlc(payment_hash, &channel_id, *tlc_id);
        }
        self.channel_states.borrow_mut().insert(channel_id, state);
    }

    fn move_channel_actor_state(&self, old_id: &Hash256, state: ChannelActorState) {
        self.channel_states.borrow_mut().remove(old_id);
        self.insert_channel_actor_state(state);
    }

    fn delete_channel_actor_state(&self, id: &Hash256) {
        self.channel_states.borrow_mut().remove(id);
    }

    fn get_channel_ids_by_pubkey(&self, _pubkey: &Pubkey) -> Vec<Hash256> {
        self.channel_states.borrow().keys().cloned().collect()
    }

    fn get_channel_states(&self, _pubkey: Option<Pubkey>) -> Vec<(Pubkey, Hash256, ChannelState)> {
        self.channel_states
            .borrow()
            .values()
            .map(|state| (state.remote_pubkey, state.id, state.state))
            .collect()
    }

    fn get_channel_state_by_outpoint(&self, _id: &OutPoint) -> Option<ChannelActorState> {
        None
    }

    fn get_all_channel_states(&self) -> Vec<ChannelActorState> {
        vec![]
    }

    fn insert_payment_custom_records(
        &self,
        _payment_hash: &Hash256,
        _custom_records: PaymentCustomRecords,
    ) {
        // No-op for tests
    }

    fn get_payment_custom_records(&self, _payment_hash: &Hash256) -> Option<PaymentCustomRecords> {
        None
    }

    fn insert_payment_hold_tlc(&self, payment_hash: Hash256, hold_tlc: HoldTlc) {
        let mut hold_tlcs = self.hold_tlcs.borrow_mut();
        let entry = hold_tlcs.entry(payment_hash).or_default();
        entry.retain(|h| h.channel_id != hold_tlc.channel_id || h.tlc_id != hold_tlc.tlc_id);
        entry.push(hold_tlc);
    }

    fn remove_payment_hold_tlc(&self, payment_hash: &Hash256, channel_id: &Hash256, tlc_id: u64) {
        self.hold_tlcs
            .borrow_mut()
            .entry(*payment_hash)
            .and_modify(|v| {
                v.retain(|h| h.channel_id != *channel_id || h.tlc_id != tlc_id);
            });
    }

    fn get_payment_hold_tlcs(&self, payment_hash: Hash256) -> Vec<HoldTlc> {
        self.hold_tlcs
            .borrow()
            .get(&payment_hash)
            .cloned()
            .unwrap_or_default()
    }

    fn get_node_hold_tlcs(&self) -> HashMap<Hash256, Vec<HoldTlc>> {
        HashMap::new()
    }

    fn get_onchain_tlc_settlement(
        &self,
        channel_id: &Hash256,
        tlc_id: TLCId,
        _payment_hash: &Hash256,
    ) -> Option<OnChainTlcSettlement> {
        self.onchain_settlements
            .borrow()
            .get(&(*channel_id, tlc_id))
            .cloned()
    }

    fn store_shutdown_settlement_record(
        &self,
        channel_id: &Hash256,
        record: &ShutdownSettlementRecord,
    ) {
        self.shutdown_settlements
            .borrow_mut()
            .insert(*channel_id, record.clone());
    }

    fn get_shutdown_settlement_record(
        &self,
        channel_id: &Hash256,
    ) -> Option<ShutdownSettlementRecord> {
        self.shutdown_settlements.borrow().get(channel_id).cloned()
    }

    fn delete_shutdown_settlement_record(&self, channel_id: &Hash256) {
        self.shutdown_settlements.borrow_mut().remove(channel_id);
    }

    fn get_local_watch_channel(&self, channel_id: &Hash256) -> Option<fiber_types::ChannelData> {
        self.watch_channels.borrow().get(channel_id).cloned()
    }
}

fn create_test_invoice(payment_hash: Hash256, amount: Option<u128>, allow_mpp: bool) -> CkbInvoice {
    let mut builder = InvoiceBuilder::new(Currency::Fibd)
        .payment_hash(payment_hash)
        .amount(amount);

    if allow_mpp {
        builder = builder
            .allow_mpp(true)
            .payment_secret(gen_rand_sha256_hash());
    }

    builder.build().expect("build invoice")
}

pub(crate) fn create_test_channel_state_with_tlc(
    channel_id: Hash256,
    tlc_id: u64,
    amount: u128,
    payment_hash: Hash256,
    total_amount: Option<u128>,
) -> ChannelActorState {
    let tlc_info = TlcInfo {
        upstream_tlc_key: None,
        status: TlcStatus::Inbound(InboundTlcStatus::Committed),
        tlc_id: TLCId::Received(tlc_id),
        amount,
        payment_hash,
        total_amount,
        payment_secret: None,
        attempt_id: None,
        expiry: now_timestamp_as_millis_u64() + 1000000,
        hash_algorithm: HashAlgorithm::CkbHash,
        onion_packet: None,
        shared_secret: TEST_SHARED_SECRET,
        is_trampoline_hop: false,
        created_at: CommitmentNumbers::default(),
        removed_reason: None,
        removed_confirmed_at: None,
        applied_flags: AppliedFlags::ADD,
        forwarding_tlc: None,
    };

    let mut tlc_state = TlcState::default();
    tlc_state.received_tlcs.tlcs.push(tlc_info);
    tlc_state.received_tlcs.next_tlc_id = tlc_id + 1;

    let seed = [0u8; 32];
    let signer = InMemorySigner::generate_from_seed(&seed);

    ChannelActorState {
        channel_signer: crate::fiber::channel_signer::ChannelSigner::local(signer.clone()),
        core: ChannelActorData {
            state: ChannelState::ChannelReady,
            signing_context: Default::default(),
            public_channel_info: None,
            local_tlc_info: ChannelTlcInfo::default(),
            remote_tlc_info: None,
            local_pubkey: gen_rand_fiber_public_key(),
            remote_pubkey: gen_rand_fiber_public_key(),
            id: channel_id,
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
            session: crate::fiber::session::new_session(channel_id, &signer.funding_key, None),
            local_channel_public_keys: signer.get_base_public_keys(),
            signer: Some(signer),
            commitment_numbers: CommitmentNumbers::default(),
            local_constraints: ChannelConstraints::default(),
            remote_constraints: ChannelConstraints::default(),
            tlc_state,
            retryable_tlc_operations: std::collections::VecDeque::new(),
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
        deferred_peer_tlc_updates: std::collections::VecDeque::new(),
        ephemeral_config: Default::default(),
        funding_abort_detail: None,
        private_key: None,
        needs_backup: false,
        pending_messages: Default::default(),
        musig2_agg_context_local_first: Default::default(),
        musig2_agg_context_remote_first: Default::default(),
    }
}

fn is_fulfill_settlement(settlement: &TlcSettlement) -> bool {
    matches!(
        settlement.remove_tlc_command().reason,
        RemoveTlcReason::RemoveTlcFulfill(_)
    )
}

fn get_error_code(settlement: &TlcSettlement) -> Option<TlcErrorCode> {
    match &settlement.remove_tlc_command().reason {
        RemoveTlcReason::RemoveTlcFail(packet) => {
            let (_, payload) = OnionErrorPacket::from_bytes(packet.onion_packet.clone())
                .xor_cipher_stream(&TEST_SHARED_SECRET)
                .split();
            TlcErr::deserialize(&payload).map(|e| e.error_code)
        }
        _ => None,
    }
}

#[test]
fn test_preimage_cleanup_detects_pending_same_hash_tlc_in_other_channel() {
    let payment_hash = gen_rand_sha256_hash();
    let current_channel_id = gen_rand_sha256_hash();
    let other_channel_id = gen_rand_sha256_hash();
    let mut current_state =
        create_test_channel_state_with_tlc(current_channel_id, 0, 1000, payment_hash, None);
    current_state.tlc_state.apply_remove_tlc(TLCId::Received(0));
    let other_state =
        create_test_channel_state_with_tlc(other_channel_id, 0, 1000, payment_hash, None);
    let store = MockStore::new()
        .with_channel_state(current_state.clone())
        .with_channel_state(other_state);

    assert!(
        has_pending_tlc_for_payment_hash(&store, &current_state, payment_hash),
        "preimage should stay while another channel has a same-hash tlc"
    );
}

#[test]
fn test_preimage_cleanup_ignores_stale_current_channel_state() {
    let payment_hash = gen_rand_sha256_hash();
    let current_channel_id = gen_rand_sha256_hash();
    let persisted_current_state =
        create_test_channel_state_with_tlc(current_channel_id, 0, 1000, payment_hash, None);
    let mut current_state = persisted_current_state.clone();
    current_state.tlc_state.apply_remove_tlc(TLCId::Received(0));
    let store = MockStore::new().with_channel_state(persisted_current_state);

    assert!(
        !has_pending_tlc_for_payment_hash(&store, &current_state, payment_hash),
        "stale persisted state for the channel currently applying removal must not keep preimage"
    );
}

#[test]
fn test_invoice_settlement_skips_pending_forwarded_tlcs() {
    let preimage = gen_rand_sha256_hash();
    let payment_hash = HashAlgorithm::CkbHash.hash(preimage).into();
    let waiting_channel_id = gen_rand_sha256_hash();
    let forwarded_channel_id = gen_rand_sha256_hash();
    let mut waiting =
        create_test_channel_state_with_tlc(waiting_channel_id, 0, 1000, payment_hash, None);
    waiting
        .waiting_forward_tlc_tasks
        .insert(TLCId::Received(0), TEST_SHARED_SECRET);
    let mut forwarded =
        create_test_channel_state_with_tlc(forwarded_channel_id, 0, 1000, payment_hash, None);
    forwarded.tlc_state.received_tlcs.tlcs[0].forwarding_tlc = Some((gen_rand_sha256_hash(), 0));
    let store = MockStore::new()
        .with_invoice(
            create_test_invoice(payment_hash, Some(1000), false),
            CkbInvoiceStatus::Open,
        )
        .with_preimage(payment_hash, preimage)
        .with_channel_state(waiting)
        .with_channel_state(forwarded);

    let settlements = SettleTlcSetCommand::new(
        payment_hash,
        vec![(waiting_channel_id, 0), (forwarded_channel_id, 0)],
        &store,
    )
    .run();

    assert!(settlements.is_empty());
    assert_eq!(
        store.get_invoice_status(&payment_hash),
        Some(CkbInvoiceStatus::Open)
    );
}

#[test]
fn test_onchain_forwarded_tlc_does_not_pay_local_invoice() {
    let preimage = gen_rand_sha256_hash();
    let payment_hash = HashAlgorithm::CkbHash.hash(preimage).into();
    let channel_id = gen_rand_sha256_hash();
    let mut state = create_test_channel_state_with_tlc(channel_id, 0, 1000, payment_hash, None);
    let tlc = &mut state.tlc_state.received_tlcs.tlcs[0];
    tlc.forwarding_tlc = Some((gen_rand_sha256_hash(), 0));
    tlc.removed_reason = Some(RemoveTlcReason::RemoveTlcFulfill(RemoveTlcFulfill {
        payment_preimage: preimage,
    }));
    let store = MockStore::new()
        .with_invoice(
            create_test_invoice(payment_hash, Some(1000), false),
            CkbInvoiceStatus::Open,
        )
        .with_channel_state(state)
        .with_onchain_preimage(
            channel_id,
            TLCId::Received(0),
            payment_hash,
            HashAlgorithm::CkbHash,
            preimage,
        );

    assert!(!SettleOnChainFulfilledInvoiceCommand::new(payment_hash, &store).run());
    assert_eq!(
        store.get_invoice_status(&payment_hash),
        Some(CkbInvoiceStatus::Open)
    );
}

#[test]
fn test_no_invoice_rejects_all_tlcs() {
    let payment_hash = gen_rand_sha256_hash();
    let channel_id_0 = gen_rand_sha256_hash();
    let channel_id_1 = gen_rand_sha256_hash();

    let store = MockStore::new()
        .with_channel_state(create_test_channel_state_with_tlc(
            channel_id_0,
            0,
            1000,
            payment_hash,
            None,
        ))
        .with_channel_state(create_test_channel_state_with_tlc(
            channel_id_1,
            1,
            2000,
            payment_hash,
            None,
        ));

    let channel_tlc_ids = vec![(channel_id_0, 0), (channel_id_1, 1)];

    let command = SettleTlcSetCommand::new(payment_hash, channel_tlc_ids, &store);
    let settlements = command.run();

    assert_eq!(settlements.len(), 2);
    for settlement in &settlements {
        assert!(!is_fulfill_settlement(settlement));
        assert_eq!(
            get_error_code(settlement),
            Some(TlcErrorCode::InvoiceCancelled)
        );
    }
}

#[test]
fn test_invoice_without_status_rejects_all() {
    let payment_hash = gen_rand_sha256_hash();
    let invoice = create_test_invoice(payment_hash, Some(1000), false);
    let channel_id = gen_rand_sha256_hash();

    // Only insert invoice but not status
    let store = MockStore::new().with_channel_state(create_test_channel_state_with_tlc(
        channel_id,
        0,
        1000,
        payment_hash,
        None,
    ));
    store.invoices.borrow_mut().insert(payment_hash, invoice);

    let channel_tlc_ids = vec![(channel_id, 0)];

    let command = SettleTlcSetCommand::new(payment_hash, channel_tlc_ids, &store);
    let settlements = command.run();

    assert_eq!(settlements.len(), 1);
    assert_eq!(
        get_error_code(&settlements[0]),
        Some(TlcErrorCode::InvoiceCancelled)
    );
}

#[test]
fn test_expired_invoice_rejects_all() {
    let payment_hash = gen_rand_sha256_hash();
    let invoice = create_test_invoice(payment_hash, Some(1000), false);
    let channel_id = gen_rand_sha256_hash();
    let store = MockStore::new()
        .with_invoice(invoice, CkbInvoiceStatus::Expired)
        .with_channel_state(create_test_channel_state_with_tlc(
            channel_id,
            0,
            1000,
            payment_hash,
            None,
        ));

    let channel_tlc_ids = vec![(channel_id, 0)];

    let command = SettleTlcSetCommand::new(payment_hash, channel_tlc_ids, &store);
    let settlements = command.run();

    assert_eq!(settlements.len(), 1);
    assert_eq!(
        get_error_code(&settlements[0]),
        Some(TlcErrorCode::InvoiceExpired)
    );
}

#[test]
fn test_cancelled_invoice_rejects_all() {
    let payment_hash = gen_rand_sha256_hash();
    let invoice = create_test_invoice(payment_hash, Some(1000), false);
    let channel_id = gen_rand_sha256_hash();
    let store = MockStore::new()
        .with_invoice(invoice, CkbInvoiceStatus::Cancelled)
        .with_channel_state(create_test_channel_state_with_tlc(
            channel_id,
            0,
            1000,
            payment_hash,
            None,
        ));

    let channel_tlc_ids = vec![(channel_id, 0)];

    let command = SettleTlcSetCommand::new(payment_hash, channel_tlc_ids, &store);
    let settlements = command.run();

    assert_eq!(settlements.len(), 1);
    assert_eq!(
        get_error_code(&settlements[0]),
        Some(TlcErrorCode::InvoiceCancelled)
    );
}

#[test]
fn test_paid_invoice_rejects_with_timeout() {
    let payment_hash = gen_rand_sha256_hash();
    let invoice = create_test_invoice(payment_hash, Some(1000), false);
    let channel_id = gen_rand_sha256_hash();
    let store = MockStore::new()
        .with_invoice(invoice, CkbInvoiceStatus::Paid)
        .with_channel_state(create_test_channel_state_with_tlc(
            channel_id,
            0,
            1000,
            payment_hash,
            None,
        ));

    let channel_tlc_ids = vec![(channel_id, 0)];

    let command = SettleTlcSetCommand::new(payment_hash, channel_tlc_ids, &store);
    let settlements = command.run();

    assert_eq!(settlements.len(), 1);
    assert_eq!(
        get_error_code(&settlements[0]),
        Some(TlcErrorCode::HoldTlcTimeout)
    );
}

#[test]
fn test_open_invoice_proceeds_to_settlement() {
    let preimage = gen_rand_sha256_hash();
    let payment_hash = Hash256::from(ckb_hash::blake2b_256(preimage));
    let invoice = create_test_invoice(payment_hash, Some(1000), false);
    let channel_id = gen_rand_sha256_hash();
    let store = MockStore::new()
        .with_invoice(invoice, CkbInvoiceStatus::Open)
        .with_preimage(payment_hash, preimage)
        .with_channel_state(create_test_channel_state_with_tlc(
            channel_id,
            0,
            1000,
            payment_hash,
            None,
        ));

    let channel_tlc_ids = vec![(channel_id, 0)];

    let command = SettleTlcSetCommand::new(payment_hash, channel_tlc_ids, &store);
    let settlements = command.run();

    assert_eq!(settlements.len(), 1);
    assert!(is_fulfill_settlement(&settlements[0]));
}

#[test]
fn test_duplicate_received_hold_set_is_noop() {
    let payment_hash = gen_rand_sha256_hash();
    let invoice = create_test_invoice(payment_hash, Some(1000), false);
    let channel_id = gen_rand_sha256_hash();
    let store = MockStore::new()
        .with_invoice(invoice, CkbInvoiceStatus::Received)
        .with_hold_tlc(payment_hash, channel_id, 0)
        .with_channel_state(create_test_channel_state_with_tlc(
            channel_id,
            0,
            1000,
            payment_hash,
            None,
        ));

    let command = SettleTlcSetCommand::new_hold_tlc_set(payment_hash, &store);
    let settlements = command.run();

    assert!(settlements.is_empty());
    assert_eq!(store.get_payment_hold_tlcs(payment_hash).len(), 1);
}

#[test]
fn test_received_hold_invoice_after_preimage_reveal_proceeds_to_settlement() {
    let preimage = gen_rand_sha256_hash();
    let payment_hash = Hash256::from(ckb_hash::blake2b_256(preimage));
    let invoice = create_test_invoice(payment_hash, Some(1000), false);
    let channel_id = gen_rand_sha256_hash();
    let store = MockStore::new()
        .with_invoice(invoice, CkbInvoiceStatus::Received)
        .with_preimage(payment_hash, preimage)
        .with_hold_tlc(payment_hash, channel_id, 0)
        .with_channel_state(create_test_channel_state_with_tlc(
            channel_id,
            0,
            1000,
            payment_hash,
            None,
        ));

    let command = SettleTlcSetCommand::new_received_hold_tlc_set(payment_hash, &store);
    let settlements = command.run();

    assert_eq!(settlements.len(), 1);
    assert!(is_fulfill_settlement(&settlements[0]));
}

#[test]
fn test_non_mpp_insufficient_amount_rejects_all() {
    let payment_hash = gen_rand_sha256_hash();
    let invoice = create_test_invoice(payment_hash, Some(1000), false);
    let channel_id_0 = gen_rand_sha256_hash();
    let channel_id_1 = gen_rand_sha256_hash();
    let store = MockStore::new()
        .with_invoice(invoice, CkbInvoiceStatus::Open)
        .with_channel_state(create_test_channel_state_with_tlc(
            channel_id_0,
            0,
            500,
            payment_hash,
            None,
        ))
        .with_channel_state(create_test_channel_state_with_tlc(
            channel_id_1,
            1,
            400,
            payment_hash,
            None,
        ));

    // All TLCs have insufficient amount
    let channel_tlc_ids = vec![(channel_id_0, 0), (channel_id_1, 1)];

    let command = SettleTlcSetCommand::new(payment_hash, channel_tlc_ids, &store);
    let settlements = command.run();

    assert_eq!(settlements.len(), 2);
    for settlement in &settlements {
        assert_eq!(
            get_error_code(settlement),
            Some(TlcErrorCode::IncorrectOrUnknownPaymentDetails)
        );
    }
}

#[test]
fn test_non_mpp_single_fulfilling_tlc_settles() {
    let preimage = gen_rand_sha256_hash();
    let payment_hash = Hash256::from(ckb_hash::blake2b_256(preimage));
    let invoice = create_test_invoice(payment_hash, Some(1000), false);
    let channel_id = gen_rand_sha256_hash();
    let store = MockStore::new()
        .with_invoice(invoice, CkbInvoiceStatus::Open)
        .with_preimage(payment_hash, preimage)
        .with_channel_state(create_test_channel_state_with_tlc(
            channel_id,
            0,
            1000,
            payment_hash,
            None,
        ));

    let channel_tlc_ids = vec![(channel_id, 0)];

    let command = SettleTlcSetCommand::new(payment_hash, channel_tlc_ids, &store);
    let settlements = command.run();

    assert_eq!(settlements.len(), 1);
    assert!(is_fulfill_settlement(&settlements[0]));
}

#[test]
fn test_non_mpp_overpaying_tlc_settles() {
    let preimage = gen_rand_sha256_hash();
    let payment_hash = Hash256::from(ckb_hash::blake2b_256(preimage));
    let invoice = create_test_invoice(payment_hash, Some(1000), false);
    let channel_id = gen_rand_sha256_hash();
    let store = MockStore::new()
        .with_invoice(invoice, CkbInvoiceStatus::Open)
        .with_preimage(payment_hash, preimage)
        .with_channel_state(create_test_channel_state_with_tlc(
            channel_id,
            0,
            2000,
            payment_hash,
            None,
        )); // Overpaying

    let channel_tlc_ids = vec![(channel_id, 0)];

    let command = SettleTlcSetCommand::new(payment_hash, channel_tlc_ids, &store);
    let settlements = command.run();

    assert_eq!(settlements.len(), 1);
    assert!(is_fulfill_settlement(&settlements[0]));
}

#[test]
fn test_non_mpp_multiple_tlcs_keeps_first_fulfilling_rejects_rest() {
    let preimage = gen_rand_sha256_hash();
    let payment_hash = Hash256::from(ckb_hash::blake2b_256(preimage));
    let invoice = create_test_invoice(payment_hash, Some(1000), false);
    let channel_id_0 = gen_rand_sha256_hash();
    let channel_id_1 = gen_rand_sha256_hash();
    let channel_id_2 = gen_rand_sha256_hash();
    let store = MockStore::new()
        .with_invoice(invoice, CkbInvoiceStatus::Open)
        .with_preimage(payment_hash, preimage)
        .with_channel_state(create_test_channel_state_with_tlc(
            channel_id_0,
            0,
            500,
            payment_hash,
            None,
        )) // Not enough
        .with_channel_state(create_test_channel_state_with_tlc(
            channel_id_1,
            1,
            1000,
            payment_hash,
            None,
        )) // Enough - should be kept
        .with_channel_state(create_test_channel_state_with_tlc(
            channel_id_2,
            2,
            1500,
            payment_hash,
            None,
        )); // Also enough but rejected

    let channel_tlc_ids = vec![(channel_id_0, 0), (channel_id_1, 1), (channel_id_2, 2)];

    let command = SettleTlcSetCommand::new(payment_hash, channel_tlc_ids, &store);
    let settlements = command.run();

    assert_eq!(settlements.len(), 3);

    // Find the fulfilled settlement (should be from channel_id_1)
    let fulfilled: Vec<_> = settlements
        .iter()
        .filter(|s| is_fulfill_settlement(s))
        .collect();
    let rejected: Vec<_> = settlements
        .iter()
        .filter(|s| !is_fulfill_settlement(s))
        .collect();

    assert_eq!(fulfilled.len(), 1);
    assert_eq!(rejected.len(), 2);

    // The fulfilled TLC should be from channel_id_1 (first one meeting the threshold)
    assert_eq!(fulfilled[0].channel_id(), channel_id_1);

    // Rejected TLCs should have HoldTlcTimeout error
    for settlement in rejected {
        assert_eq!(
            get_error_code(settlement),
            Some(TlcErrorCode::HoldTlcTimeout)
        );
    }
}

#[test]
fn test_mpp_inconsistent_total_amount_rejects_all() {
    let payment_hash = gen_rand_sha256_hash();
    let invoice = create_test_invoice(payment_hash, Some(3000), true);
    let channel_id_0 = gen_rand_sha256_hash();
    let channel_id_1 = gen_rand_sha256_hash();
    let channel_id_2 = gen_rand_sha256_hash();
    let store = MockStore::new()
        .with_invoice(invoice, CkbInvoiceStatus::Open)
        .with_channel_state(create_test_channel_state_with_tlc(
            channel_id_0,
            0,
            1000,
            payment_hash,
            Some(3000),
        ))
        .with_channel_state(create_test_channel_state_with_tlc(
            channel_id_1,
            1,
            1000,
            payment_hash,
            Some(4000),
        )) // Different!
        .with_channel_state(create_test_channel_state_with_tlc(
            channel_id_2,
            2,
            1000,
            payment_hash,
            Some(3000),
        ));

    // TLCs with inconsistent total_amount
    let channel_tlc_ids = vec![(channel_id_0, 0), (channel_id_1, 1), (channel_id_2, 2)];

    let command = SettleTlcSetCommand::new(payment_hash, channel_tlc_ids, &store);
    let settlements = command.run();

    assert_eq!(settlements.len(), 3);
    for settlement in &settlements {
        assert_eq!(
            get_error_code(settlement),
            Some(TlcErrorCode::IncorrectOrUnknownPaymentDetails)
        );
    }
}

#[test]
fn test_mpp_total_amount_below_invoice_rejects_all() {
    let payment_hash = gen_rand_sha256_hash();
    let invoice = create_test_invoice(payment_hash, Some(5000), true);
    let channel_id_0 = gen_rand_sha256_hash();
    let channel_id_1 = gen_rand_sha256_hash();
    let store = MockStore::new()
        .with_invoice(invoice, CkbInvoiceStatus::Open)
        .with_channel_state(create_test_channel_state_with_tlc(
            channel_id_0,
            0,
            1000,
            payment_hash,
            Some(3000),
        ))
        .with_channel_state(create_test_channel_state_with_tlc(
            channel_id_1,
            1,
            1000,
            payment_hash,
            Some(3000),
        ));

    // total_amount is less than invoice amount
    let channel_tlc_ids = vec![(channel_id_0, 0), (channel_id_1, 1)];

    let command = SettleTlcSetCommand::new(payment_hash, channel_tlc_ids, &store);
    let settlements = command.run();

    assert_eq!(settlements.len(), 2);
    for settlement in &settlements {
        assert_eq!(
            get_error_code(settlement),
            Some(TlcErrorCode::IncorrectOrUnknownPaymentDetails)
        );
    }
}

#[test]
fn test_mpp_not_enough_accumulated_returns_empty() {
    let payment_hash = gen_rand_sha256_hash();
    let invoice = create_test_invoice(payment_hash, Some(3000), true);
    let channel_id = gen_rand_sha256_hash();
    let store = MockStore::new()
        .with_invoice(invoice, CkbInvoiceStatus::Open)
        .with_channel_state(create_test_channel_state_with_tlc(
            channel_id,
            0,
            1000,
            payment_hash,
            Some(3000),
        ));

    // Only 1000 accumulated, need 3000
    let channel_tlc_ids = vec![(channel_id, 0)];

    let command = SettleTlcSetCommand::new(payment_hash, channel_tlc_ids, &store);
    let settlements = command.run();

    // Not enough to fulfill, should return empty (waiting for more TLCs)
    assert!(settlements.is_empty());
}

#[test]
fn test_mpp_accumulated_fulfills_settles_all() {
    let preimage = gen_rand_sha256_hash();
    let payment_hash = Hash256::from(ckb_hash::blake2b_256(preimage));
    let invoice = create_test_invoice(payment_hash, Some(3000), true);
    let channel_id_0 = gen_rand_sha256_hash();
    let channel_id_1 = gen_rand_sha256_hash();
    let channel_id_2 = gen_rand_sha256_hash();
    let store = MockStore::new()
        .with_invoice(invoice, CkbInvoiceStatus::Open)
        .with_preimage(payment_hash, preimage)
        .with_channel_state(create_test_channel_state_with_tlc(
            channel_id_0,
            0,
            1000,
            payment_hash,
            Some(3000),
        ))
        .with_channel_state(create_test_channel_state_with_tlc(
            channel_id_1,
            1,
            1000,
            payment_hash,
            Some(3000),
        ))
        .with_channel_state(create_test_channel_state_with_tlc(
            channel_id_2,
            2,
            1000,
            payment_hash,
            Some(3000),
        ));

    // Exactly enough: 1000 + 1000 + 1000 = 3000
    let channel_tlc_ids = vec![(channel_id_0, 0), (channel_id_1, 1), (channel_id_2, 2)];

    let command = SettleTlcSetCommand::new(payment_hash, channel_tlc_ids, &store);
    let settlements = command.run();

    assert_eq!(settlements.len(), 3);
    for settlement in &settlements {
        assert!(is_fulfill_settlement(settlement));
    }
}

#[test]
fn test_mpp_overpaid_tlcs_rejected() {
    let preimage = gen_rand_sha256_hash();
    let payment_hash = Hash256::from(ckb_hash::blake2b_256(preimage));
    let invoice = create_test_invoice(payment_hash, Some(3000), true);
    let channel_id_0 = gen_rand_sha256_hash();
    let channel_id_1 = gen_rand_sha256_hash();
    let channel_id_2 = gen_rand_sha256_hash();
    let store = MockStore::new()
        .with_invoice(invoice, CkbInvoiceStatus::Open)
        .with_preimage(payment_hash, preimage)
        .with_channel_state(create_test_channel_state_with_tlc(
            channel_id_0,
            0,
            2000,
            payment_hash,
            Some(3000),
        ))
        .with_channel_state(create_test_channel_state_with_tlc(
            channel_id_1,
            1,
            2000,
            payment_hash,
            Some(3000),
        ))
        .with_channel_state(create_test_channel_state_with_tlc(
            channel_id_2,
            2,
            2000,
            payment_hash,
            Some(3000),
        )); // Overpaid

    // More than enough: 2000 + 2000 + 2000 = 6000 (need 3000)
    // Should keep first two and reject third
    let channel_tlc_ids = vec![(channel_id_0, 0), (channel_id_1, 1), (channel_id_2, 2)];

    let command = SettleTlcSetCommand::new(payment_hash, channel_tlc_ids, &store);
    let settlements = command.run();

    assert_eq!(settlements.len(), 3);

    let fulfilled: Vec<_> = settlements
        .iter()
        .filter(|s| is_fulfill_settlement(s))
        .collect();
    let rejected: Vec<_> = settlements
        .iter()
        .filter(|s| !is_fulfill_settlement(s))
        .collect();

    assert_eq!(fulfilled.len(), 2);
    assert_eq!(rejected.len(), 1);

    // Overpaid TLC should be rejected
    assert_eq!(rejected[0].channel_id(), channel_id_2);
    assert_eq!(
        get_error_code(rejected[0]),
        Some(TlcErrorCode::HoldTlcTimeout)
    );
}

#[test]
fn test_mpp_single_tlc_consistent_total_amount_check_passes() {
    let preimage = gen_rand_sha256_hash();
    let payment_hash = Hash256::from(ckb_hash::blake2b_256(preimage));
    let invoice = create_test_invoice(payment_hash, Some(1000), true);
    let channel_id = gen_rand_sha256_hash();
    let store = MockStore::new()
        .with_invoice(invoice, CkbInvoiceStatus::Open)
        .with_preimage(payment_hash, preimage)
        .with_channel_state(create_test_channel_state_with_tlc(
            channel_id,
            0,
            1000,
            payment_hash,
            Some(1000),
        ));

    // Single TLC for MPP invoice - should not fail consistency check
    let channel_tlc_ids = vec![(channel_id, 0)];

    let command = SettleTlcSetCommand::new(payment_hash, channel_tlc_ids, &store);
    let settlements = command.run();

    assert_eq!(settlements.len(), 1);
    assert!(is_fulfill_settlement(&settlements[0]));
}

#[test]
fn test_no_preimage_skips_settlement() {
    let payment_hash = gen_rand_sha256_hash();
    let invoice = create_test_invoice(payment_hash, Some(1000), false);
    let channel_id = gen_rand_sha256_hash();
    let store = MockStore::new()
        .with_invoice(invoice, CkbInvoiceStatus::Open)
        .with_channel_state(create_test_channel_state_with_tlc(
            channel_id,
            0,
            1000,
            payment_hash,
            None,
        ));
    // Note: no preimage added

    let channel_tlc_ids = vec![(channel_id, 0)];

    let command = SettleTlcSetCommand::new(payment_hash, channel_tlc_ids, &store);
    let settlements = command.run();

    // Should skip settlement and return empty
    assert!(settlements.is_empty());
}

#[test]
fn test_open_invoice_marked_as_received() {
    let preimage = gen_rand_sha256_hash();
    let payment_hash = Hash256::from(ckb_hash::blake2b_256(preimage));
    let invoice = create_test_invoice(payment_hash, Some(1000), false);
    let channel_id = gen_rand_sha256_hash();
    let store = MockStore::new()
        .with_invoice(invoice, CkbInvoiceStatus::Open)
        .with_preimage(payment_hash, preimage)
        .with_channel_state(create_test_channel_state_with_tlc(
            channel_id,
            0,
            1000,
            payment_hash,
            None,
        ));

    let channel_tlc_ids = vec![(channel_id, 0)];

    let command = SettleTlcSetCommand::new(payment_hash, channel_tlc_ids, &store);
    let _settlements = command.run();

    // Check that invoice status was updated to Received
    assert_eq!(
        store.get_invoice_status(&payment_hash),
        Some(CkbInvoiceStatus::Received)
    );
}

#[test]
fn test_received_invoice_not_updated() {
    let preimage = gen_rand_sha256_hash();
    let payment_hash = Hash256::from(ckb_hash::blake2b_256(preimage));
    let invoice = create_test_invoice(payment_hash, Some(1000), false);
    let channel_id = gen_rand_sha256_hash();
    let store = MockStore::new()
        .with_invoice(invoice, CkbInvoiceStatus::Received)
        .with_preimage(payment_hash, preimage)
        .with_channel_state(create_test_channel_state_with_tlc(
            channel_id,
            0,
            1000,
            payment_hash,
            None,
        ));

    let channel_tlc_ids = vec![(channel_id, 0)];

    let command = SettleTlcSetCommand::new(payment_hash, channel_tlc_ids, &store);
    let _settlements = command.run();

    // Status should remain Received
    assert_eq!(
        store.get_invoice_status(&payment_hash),
        Some(CkbInvoiceStatus::Received)
    );
}

#[test]
fn test_received_invoice_can_be_settled_after_invoice_expiry() {
    // When an invoice is in Received status, it should still be settleable
    // even after the invoice expiry time has passed. This is because the TLCs
    // have already arrived and are held - we should still allow settlement
    // as long as the TLCs themselves haven't expired.

    let preimage = gen_rand_sha256_hash();
    let payment_hash = Hash256::from(ckb_hash::blake2b_256(preimage));

    // Create invoice with 1 second expiry
    let invoice = InvoiceBuilder::new(Currency::Fibd)
        .payment_hash(payment_hash)
        .amount(Some(1000))
        .expiry_time(std::time::Duration::from_secs(1))
        .build()
        .expect("build invoice");

    // Wait for invoice to expire
    std::thread::sleep(std::time::Duration::from_millis(1100));
    assert!(invoice.is_expired(), "Invoice should be expired");

    let channel_id = gen_rand_sha256_hash();
    let store = MockStore::new()
        .with_invoice(invoice, CkbInvoiceStatus::Received)
        .with_preimage(payment_hash, preimage)
        .with_hold_tlc(payment_hash, channel_id, 0)
        .with_channel_state(create_test_channel_state_with_tlc(
            channel_id,
            0,
            1000,
            payment_hash,
            None,
        ));

    // Use preimage-reveal retry path so Received is allowed and invoice expiry is ignored.
    let command = SettleTlcSetCommand::new_received_hold_tlc_set(payment_hash, &store);
    let settlements = command.run();

    // Should still succeed with fulfill (not fail)
    assert_eq!(settlements.len(), 1);
    assert!(is_fulfill_settlement(&settlements[0]));
}

#[test]
fn test_open_invoice_with_expired_expiry_rejects_tlcs() {
    // When an invoice is still in Open status but its expiry time has passed,
    // all TLCs should be rejected with InvoiceExpired error.

    let preimage = gen_rand_sha256_hash();
    let payment_hash = Hash256::from(ckb_hash::blake2b_256(preimage));

    // Create invoice with 1 second expiry
    let invoice = InvoiceBuilder::new(Currency::Fibd)
        .payment_hash(payment_hash)
        .amount(Some(1000))
        .expiry_time(std::time::Duration::from_secs(1))
        .build()
        .expect("build invoice");

    // Wait for invoice to expire
    std::thread::sleep(std::time::Duration::from_millis(1100));
    assert!(invoice.is_expired(), "Invoice should be expired");

    let channel_id = gen_rand_sha256_hash();
    let store = MockStore::new()
        .with_invoice(invoice, CkbInvoiceStatus::Open) // Still Open, not Received
        .with_preimage(payment_hash, preimage)
        .with_channel_state(create_test_channel_state_with_tlc(
            channel_id,
            0,
            1000,
            payment_hash,
            None,
        ));

    let channel_tlc_ids = vec![(channel_id, 0)];

    let command = SettleTlcSetCommand::new(payment_hash, channel_tlc_ids, &store);
    let settlements = command.run();

    // Should reject with InvoiceExpired
    assert_eq!(settlements.len(), 1);
    assert!(!is_fulfill_settlement(&settlements[0]));
    assert_eq!(
        get_error_code(&settlements[0]),
        Some(TlcErrorCode::InvoiceExpired)
    );
}

#[test]
fn test_empty_tlcs_returns_empty() {
    let payment_hash = gen_rand_sha256_hash();
    let invoice = create_test_invoice(payment_hash, Some(1000), false);
    let store = MockStore::new().with_invoice(invoice, CkbInvoiceStatus::Open);

    let channel_tlc_ids: Vec<(Hash256, u64)> = vec![];

    let command = SettleTlcSetCommand::new(payment_hash, channel_tlc_ids, &store);
    let settlements = command.run();

    assert!(settlements.is_empty());
}

#[test]
fn test_invoice_without_amount_accepts_any() {
    let preimage = gen_rand_sha256_hash();
    let payment_hash = Hash256::from(ckb_hash::blake2b_256(preimage));
    let invoice = create_test_invoice(payment_hash, None, false); // No amount
    let channel_id = gen_rand_sha256_hash();
    let store = MockStore::new()
        .with_invoice(invoice, CkbInvoiceStatus::Open)
        .with_preimage(payment_hash, preimage)
        .with_channel_state(create_test_channel_state_with_tlc(
            channel_id,
            0,
            1,
            payment_hash,
            None,
        )); // Any amount should be accepted

    let channel_tlc_ids = vec![(channel_id, 0)];

    let command = SettleTlcSetCommand::new(payment_hash, channel_tlc_ids, &store);
    let settlements = command.run();

    assert_eq!(settlements.len(), 1);
    assert!(is_fulfill_settlement(&settlements[0]));
}

#[test]
fn test_tlc_settlement_accessors() {
    let preimage = gen_rand_sha256_hash();
    let payment_hash = Hash256::from(ckb_hash::blake2b_256(preimage));
    let invoice = create_test_invoice(payment_hash, Some(1000), false);
    let channel_id = gen_rand_sha256_hash();
    let tlc_id = 42u64;
    let store = MockStore::new()
        .with_invoice(invoice, CkbInvoiceStatus::Open)
        .with_preimage(payment_hash, preimage)
        .with_channel_state(create_test_channel_state_with_tlc(
            channel_id,
            tlc_id,
            1000,
            payment_hash,
            None,
        ));

    let channel_tlc_ids = vec![(channel_id, tlc_id)];

    let command = SettleTlcSetCommand::new(payment_hash, channel_tlc_ids, &store);
    let settlements = command.run();

    assert_eq!(settlements.len(), 1);
    let settlement = &settlements[0];

    assert_eq!(settlement.channel_id(), channel_id);
    assert_eq!(settlement.tlc_id(), tlc_id);
    assert!(matches!(
        settlement.remove_tlc_command().reason,
        RemoveTlcReason::RemoveTlcFulfill(_)
    ));
}

/// Runs `f` and counts the ERROR events it emits on this thread.
fn count_error_events<T>(f: impl FnOnce() -> T) -> (T, usize) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tracing_subscriber::layer::SubscriberExt;

    struct ErrorCounter(Arc<AtomicUsize>);

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for ErrorCounter {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _ctx: tracing_subscriber::layer::Context<'_, S>,
        ) {
            if *event.metadata().level() == tracing::Level::ERROR {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
    }

    let errors = Arc::new(AtomicUsize::new(0));
    let counter =
        tracing::Dispatch::new(tracing_subscriber::registry().with(ErrorCounter(errors.clone())));
    // tracing caches a callsite's interest when the callsite is first hit. While only one
    // dispatcher is alive, it asks only the default of the thread that hits it, which can be
    // another test's thread with no subscriber. A second live dispatcher makes it ask all.
    let _second = tracing::Dispatch::new(tracing_subscriber::registry());
    let result = tracing::dispatcher::with_default(&counter, f);
    (result, errors.load(Ordering::SeqCst))
}

#[test]
fn test_hold_invoice_payment_logs_no_error_when_nothing_is_rejected() {
    let preimage = gen_rand_sha256_hash();
    let payment_hash = Hash256::from(ckb_hash::blake2b_256(preimage));
    let invoice = create_test_invoice(payment_hash, Some(1000), false);
    let channel_id = gen_rand_sha256_hash();
    let store = MockStore::new()
        .with_invoice(invoice, CkbInvoiceStatus::Open)
        .with_hold_tlc(payment_hash, channel_id, 0)
        .with_channel_state(create_test_channel_state_with_tlc(
            channel_id,
            0,
            1000,
            payment_hash,
            None,
        ));

    // The TLC is held: the invoice becomes Received and nothing is settled yet.
    let (settlements, held_errors) =
        count_error_events(|| SettleTlcSetCommand::new_hold_tlc_set(payment_hash, &store).run());
    assert!(settlements.is_empty());
    assert_eq!(
        store.get_invoice_status(&payment_hash),
        Some(CkbInvoiceStatus::Received)
    );

    // The preimage is revealed: the held TLC is fulfilled.
    store.insert_preimage(payment_hash, preimage);
    let (settlements, settled_errors) = count_error_events(|| {
        SettleTlcSetCommand::new_received_hold_tlc_set(payment_hash, &store).run()
    });
    assert_eq!(settlements.len(), 1);
    assert!(is_fulfill_settlement(&settlements[0]));

    assert_eq!(
        [held_errors, settled_errors],
        [0, 0],
        "ERROR events when holding and when fulfilling the only TLC"
    );
}

#[test]
fn test_settlement_logs_no_error_when_nothing_is_rejected() {
    // Non-MPP, one TLC that pays the invoice.
    let preimage = gen_rand_sha256_hash();
    let payment_hash = Hash256::from(ckb_hash::blake2b_256(preimage));
    let channel_id = gen_rand_sha256_hash();
    let store = MockStore::new()
        .with_invoice(
            create_test_invoice(payment_hash, Some(1000), false),
            CkbInvoiceStatus::Open,
        )
        .with_preimage(payment_hash, preimage)
        .with_channel_state(create_test_channel_state_with_tlc(
            channel_id,
            0,
            1000,
            payment_hash,
            None,
        ));
    let (settlements, non_mpp_errors) = count_error_events(|| {
        SettleTlcSetCommand::new(payment_hash, vec![(channel_id, 0)], &store).run()
    });
    assert_eq!(settlements.len(), 1);
    assert!(is_fulfill_settlement(&settlements[0]));

    // MPP, two parts that pay the invoice exactly.
    let preimage = gen_rand_sha256_hash();
    let payment_hash = Hash256::from(ckb_hash::blake2b_256(preimage));
    let channel_id_0 = gen_rand_sha256_hash();
    let channel_id_1 = gen_rand_sha256_hash();
    let store = MockStore::new()
        .with_invoice(
            create_test_invoice(payment_hash, Some(2000), true),
            CkbInvoiceStatus::Open,
        )
        .with_preimage(payment_hash, preimage)
        .with_channel_state(create_test_channel_state_with_tlc(
            channel_id_0,
            0,
            1000,
            payment_hash,
            Some(2000),
        ))
        .with_channel_state(create_test_channel_state_with_tlc(
            channel_id_1,
            1,
            1000,
            payment_hash,
            Some(2000),
        ));
    let (settlements, mpp_errors) = count_error_events(|| {
        SettleTlcSetCommand::new(
            payment_hash,
            vec![(channel_id_0, 0), (channel_id_1, 1)],
            &store,
        )
        .run()
    });
    assert_eq!(settlements.len(), 2);
    assert!(settlements.iter().all(is_fulfill_settlement));

    // A hold set with no TLCs left in the store.
    let payment_hash = gen_rand_sha256_hash();
    let store = MockStore::new().with_invoice(
        create_test_invoice(payment_hash, Some(1000), false),
        CkbInvoiceStatus::Open,
    );
    let (settlements, empty_set_errors) =
        count_error_events(|| SettleTlcSetCommand::new_hold_tlc_set(payment_hash, &store).run());
    assert!(settlements.is_empty());

    assert_eq!(
        [non_mpp_errors, mpp_errors, empty_set_errors],
        [0, 0, 0],
        "ERROR events for a non-MPP payment, an MPP payment and an empty TLC set"
    );
}

#[test]
fn test_rejected_tlcs_are_still_logged_as_error() {
    let preimage = gen_rand_sha256_hash();
    let payment_hash = Hash256::from(ckb_hash::blake2b_256(preimage));
    let channel_id_0 = gen_rand_sha256_hash();
    let channel_id_1 = gen_rand_sha256_hash();
    let store = MockStore::new()
        .with_invoice(
            create_test_invoice(payment_hash, Some(1000), false),
            CkbInvoiceStatus::Open,
        )
        .with_preimage(payment_hash, preimage)
        .with_channel_state(create_test_channel_state_with_tlc(
            channel_id_0,
            0,
            1000,
            payment_hash,
            None,
        ))
        .with_channel_state(create_test_channel_state_with_tlc(
            channel_id_1,
            1,
            1000,
            payment_hash,
            None,
        ));

    // Two TLCs for a non-MPP invoice: one is fulfilled, the other rejected.
    let (settlements, extra_tlc_errors) = count_error_events(|| {
        SettleTlcSetCommand::new(
            payment_hash,
            vec![(channel_id_0, 0), (channel_id_1, 1)],
            &store,
        )
        .run()
    });
    assert_eq!(settlements.len(), 2);
    assert_eq!(
        settlements
            .iter()
            .filter(|s| is_fulfill_settlement(s))
            .count(),
        1
    );

    // A paid invoice rejects a late TLC.
    let payment_hash = gen_rand_sha256_hash();
    let channel_id = gen_rand_sha256_hash();
    let store = MockStore::new()
        .with_invoice(
            create_test_invoice(payment_hash, Some(1000), false),
            CkbInvoiceStatus::Paid,
        )
        .with_channel_state(create_test_channel_state_with_tlc(
            channel_id,
            0,
            1000,
            payment_hash,
            None,
        ));
    let (settlements, paid_invoice_errors) = count_error_events(|| {
        SettleTlcSetCommand::new(payment_hash, vec![(channel_id, 0)], &store).run()
    });
    assert_eq!(settlements.len(), 1);
    assert_eq!(
        get_error_code(&settlements[0]),
        Some(TlcErrorCode::HoldTlcTimeout)
    );

    assert_eq!(
        [extra_tlc_errors, paid_invoice_errors],
        [1, 1],
        "ERROR events for a rejected extra TLC and a TLC on a paid invoice"
    );
}

#[test]
fn test_mpp_excludes_failed_and_queued_fail_tlcs_for_hold_and_non_hold_invoices() {
    use fiber_types::{RemoveTlcReason, TlcErr, TlcErrPacket};

    for (is_non_hold, fail_via_queue) in
        [(true, true), (true, false), (false, true), (false, false)]
    {
        let preimage = gen_rand_sha256_hash();
        let payment_hash = Hash256::from(ckb_hash::blake2b_256(preimage));
        let channel_0 = gen_rand_sha256_hash();
        let channel_1 = gen_rand_sha256_hash();

        let mut state_0 =
            create_test_channel_state_with_tlc(channel_0, 0, 500, payment_hash, Some(1000));
        let fail_reason = RemoveTlcReason::RemoveTlcFail(TlcErrPacket::new(
            TlcErr::new(TlcErrorCode::HoldTlcTimeout),
            &[0u8; 32],
        ));
        if fail_via_queue {
            // Simulates a RemoveTlcFail queued while the channel is in WaitingTlcAck.
            state_0.retryable_tlc_operations.push_back(
                fiber_types::RetryableTlcOperation::RemoveTlc(TLCId::Received(0), fail_reason),
            );
        } else {
            state_0
                .tlc_state
                .received_tlcs
                .tlcs
                .first_mut()
                .unwrap()
                .removed_reason = Some(fail_reason);
        }
        let state_1 =
            create_test_channel_state_with_tlc(channel_1, 1, 500, payment_hash, Some(1000));

        let mut store = MockStore::new()
            .with_invoice(
                create_test_invoice(payment_hash, Some(1000), true),
                CkbInvoiceStatus::Open,
            )
            .with_channel_state(state_0)
            .with_channel_state(state_1)
            .with_hold_tlc(payment_hash, channel_0, 0)
            .with_hold_tlc(payment_hash, channel_1, 1);
        if is_non_hold {
            store = store.with_preimage(payment_hash, preimage);
        }

        let settlements = SettleTlcSetCommand::new_hold_tlc_set(payment_hash, &store).run();
        assert!(
            settlements.is_empty(),
            "failed/queued-fail MPP part must not allow underpaid settlement (is_non_hold={is_non_hold}, fail_via_queue={fail_via_queue})"
        );
        assert_eq!(
            store.get_invoice_status(&payment_hash),
            Some(CkbInvoiceStatus::Open),
            "invoice must remain Open when one MPP part is already failed/queued-fail"
        );
    }
}

#[test]
fn test_mpp_retains_queued_fulfill_tlc_during_settlement_retry() {
    use fiber_types::{RemoveTlcFulfill, RemoveTlcReason};

    let preimage = gen_rand_sha256_hash();
    let payment_hash = Hash256::from(ckb_hash::blake2b_256(preimage));
    let channel_0 = gen_rand_sha256_hash();
    let channel_1 = gen_rand_sha256_hash();

    let mut state_0 =
        create_test_channel_state_with_tlc(channel_0, 0, 500, payment_hash, Some(1000));
    state_0
        .retryable_tlc_operations
        .push_back(fiber_types::RetryableTlcOperation::RemoveTlc(
            TLCId::Received(0),
            RemoveTlcReason::RemoveTlcFulfill(RemoveTlcFulfill {
                payment_preimage: preimage,
            }),
        ));
    let state_1 = create_test_channel_state_with_tlc(channel_1, 1, 500, payment_hash, Some(1000));

    let store = MockStore::new()
        .with_invoice(
            create_test_invoice(payment_hash, Some(1000), true),
            CkbInvoiceStatus::Open,
        )
        .with_preimage(payment_hash, preimage)
        .with_channel_state(state_0)
        .with_channel_state(state_1)
        .with_hold_tlc(payment_hash, channel_0, 0)
        .with_hold_tlc(payment_hash, channel_1, 1);

    let settlements = SettleTlcSetCommand::new_hold_tlc_set(payment_hash, &store).run();
    assert_eq!(settlements.len(), 2);
    assert!(settlements.iter().all(is_fulfill_settlement));
    assert_eq!(
        store.get_invoice_status(&payment_hash),
        Some(CkbInvoiceStatus::Received)
    );
}

#[test]
fn test_received_hold_settle_rejects_overpaid_and_counts_already_fulfilling() {
    use fiber_types::{RemoveTlcFulfill, RemoveTlcReason};

    // Case 1: Hold MPP invoice already marked Received, then an extra overpaid TLC arrives
    // before preimage reveal. Settling must fulfill only enough parts to cover the invoice
    // and reject the overpaid TLC.
    let preimage = gen_rand_sha256_hash();
    let payment_hash = Hash256::from(ckb_hash::blake2b_256(preimage));
    let ch0 = gen_rand_sha256_hash();
    let ch1 = gen_rand_sha256_hash();
    let ch2 = gen_rand_sha256_hash();

    let store = MockStore::new()
        .with_invoice(
            create_test_invoice(payment_hash, Some(1000), true),
            CkbInvoiceStatus::Received,
        )
        .with_preimage(payment_hash, preimage)
        .with_channel_state(create_test_channel_state_with_tlc(
            ch0,
            0,
            600,
            payment_hash,
            Some(1000),
        ))
        .with_channel_state(create_test_channel_state_with_tlc(
            ch1,
            1,
            400,
            payment_hash,
            Some(1000),
        ))
        .with_channel_state(create_test_channel_state_with_tlc(
            ch2,
            2,
            500,
            payment_hash,
            Some(1000),
        ))
        .with_hold_tlc(payment_hash, ch0, 0)
        .with_hold_tlc(payment_hash, ch1, 1)
        .with_hold_tlc(payment_hash, ch2, 2);

    let settlements = SettleTlcSetCommand::new_received_hold_tlc_set(payment_hash, &store).run();
    assert_eq!(settlements.len(), 3);
    assert_eq!(
        settlements
            .iter()
            .filter(|s| is_fulfill_settlement(s))
            .count(),
        2
    );
    assert_eq!(
        settlements
            .iter()
            .filter(|s| get_error_code(s) == Some(TlcErrorCode::HoldTlcTimeout))
            .count(),
        1
    );

    // Case 2: One MPP part (600) is already fulfilling on ch0 (and removed from payment_hold_tlcs);
    // ch1 (400) completes the invoice and ch2 (500) is rejected as overpaid.
    let mut state_0 = create_test_channel_state_with_tlc(ch0, 0, 600, payment_hash, Some(1000));
    state_0
        .tlc_state
        .received_tlcs
        .tlcs
        .iter_mut()
        .find(|t| t.tlc_id == TLCId::Received(0))
        .unwrap()
        .removed_reason = Some(RemoveTlcReason::RemoveTlcFulfill(RemoveTlcFulfill {
        payment_preimage: preimage,
    }));
    let store2 = MockStore::new()
        .with_invoice(
            create_test_invoice(payment_hash, Some(1000), true),
            CkbInvoiceStatus::Received,
        )
        .with_preimage(payment_hash, preimage)
        .with_channel_state(state_0)
        .with_channel_state(create_test_channel_state_with_tlc(
            ch1,
            1,
            400,
            payment_hash,
            Some(1000),
        ))
        .with_channel_state(create_test_channel_state_with_tlc(
            ch2,
            2,
            500,
            payment_hash,
            Some(1000),
        ))
        .with_hold_tlc(payment_hash, ch1, 1)
        .with_hold_tlc(payment_hash, ch2, 2);

    let settlements2 = SettleTlcSetCommand::new_received_hold_tlc_set(payment_hash, &store2).run();
    assert_eq!(settlements2.len(), 2);
    assert_eq!(
        settlements2
            .iter()
            .filter(|s| is_fulfill_settlement(s))
            .count(),
        1
    );
    assert_eq!(
        settlements2
            .iter()
            .filter(|s| get_error_code(s) == Some(TlcErrorCode::HoldTlcTimeout))
            .count(),
        1
    );
}

#[test]
fn test_hold_mpp_counts_closed_awaiting_onchain_part_and_settles_open_part() {
    use fiber_types::{CloseFlags, RemoveTlcReason, TlcErr, TlcErrPacket};

    // Case 1: Split hold-MPP invoice (1000) is Received and preimage is revealed.
    // Part 0 (600) is on a force-closed channel waiting on-chain settlement (claimable by
    // watchtower), and part 1 (400) is on an open ChannelReady channel. The open part must
    // be fulfilled off-chain without emitting an off-chain settlement to the closed channel.
    let preimage = gen_rand_sha256_hash();
    let payment_hash = Hash256::from(ckb_hash::blake2b_256(preimage));
    let ch_closed = gen_rand_sha256_hash();
    let ch_open = gen_rand_sha256_hash();
    let ch_overpaid = gen_rand_sha256_hash();

    let mut closed_state =
        create_test_channel_state_with_tlc(ch_closed, 0, 600, payment_hash, Some(1000));
    closed_state.state = ChannelState::Closed(
        CloseFlags::UNCOOPERATIVE_REMOTE | CloseFlags::WAITING_ONCHAIN_SETTLEMENT,
    );
    let open_state = create_test_channel_state_with_tlc(ch_open, 1, 400, payment_hash, Some(1000));

    let store = MockStore::new()
        .with_invoice(
            create_test_invoice(payment_hash, Some(1000), true),
            CkbInvoiceStatus::Received,
        )
        .with_preimage(payment_hash, preimage)
        .with_channel_state(closed_state.clone())
        .with_channel_state(open_state.clone())
        .with_hold_tlc(payment_hash, ch_closed, 0)
        .with_hold_tlc(payment_hash, ch_open, 1);

    let settlements = SettleTlcSetCommand::new_received_hold_tlc_set(payment_hash, &store).run();
    assert_eq!(settlements.len(), 1);
    assert_eq!(settlements[0].channel_id(), ch_open);
    assert_eq!(settlements[0].tlc_id(), 1);
    assert!(is_fulfill_settlement(&settlements[0]));

    // Case 2: With an additional overpaid open part (500), the closed part (600) + open part (400)
    // satisfy the invoice total (1000), so ch_open is fulfilled and ch_overpaid is rejected.
    let overpaid_state =
        create_test_channel_state_with_tlc(ch_overpaid, 2, 500, payment_hash, Some(1000));
    let store_overpaid = MockStore::new()
        .with_invoice(
            create_test_invoice(payment_hash, Some(1000), true),
            CkbInvoiceStatus::Received,
        )
        .with_preimage(payment_hash, preimage)
        .with_channel_state(closed_state.clone())
        .with_channel_state(open_state.clone())
        .with_channel_state(overpaid_state)
        .with_hold_tlc(payment_hash, ch_closed, 0)
        .with_hold_tlc(payment_hash, ch_open, 1)
        .with_hold_tlc(payment_hash, ch_overpaid, 2);

    let settlements_overpaid =
        SettleTlcSetCommand::new_received_hold_tlc_set(payment_hash, &store_overpaid).run();
    assert_eq!(settlements_overpaid.len(), 2);
    let fulfilled: Vec<_> = settlements_overpaid
        .iter()
        .filter(|s| is_fulfill_settlement(s))
        .collect();
    let rejected: Vec<_> = settlements_overpaid
        .iter()
        .filter(|s| !is_fulfill_settlement(s))
        .collect();
    assert_eq!(fulfilled.len(), 1);
    assert_eq!(fulfilled[0].channel_id(), ch_open);
    assert_eq!(rejected.len(), 1);
    assert_eq!(rejected[0].channel_id(), ch_overpaid);
    assert_eq!(
        get_error_code(rejected[0]),
        Some(TlcErrorCode::HoldTlcTimeout)
    );

    // Case 3: Open hold-MPP invoice (preimage not yet revealed): closed awaiting-onchain part (600)
    // + open part (400) marks the invoice Received while waiting for preimage reveal.
    let store_open = MockStore::new()
        .with_invoice(
            create_test_invoice(payment_hash, Some(1000), true),
            CkbInvoiceStatus::Open,
        )
        .with_channel_state(closed_state.clone())
        .with_channel_state(open_state.clone())
        .with_hold_tlc(payment_hash, ch_closed, 0)
        .with_hold_tlc(payment_hash, ch_open, 1);

    let settlements_open = SettleTlcSetCommand::new_hold_tlc_set(payment_hash, &store_open).run();
    assert!(settlements_open.is_empty());
    assert_eq!(
        store_open.get_invoice_status(&payment_hash),
        Some(CkbInvoiceStatus::Received)
    );

    // Case 4: A cooperatively closed channel or a force-closed TLC already marked RemoveTlcFail
    // must NOT count toward the settlement total.
    let mut coop_closed_state =
        create_test_channel_state_with_tlc(ch_closed, 0, 600, payment_hash, Some(1000));
    coop_closed_state.state = ChannelState::Closed(CloseFlags::COOPERATIVE);
    let store_coop = MockStore::new()
        .with_invoice(
            create_test_invoice(payment_hash, Some(1000), true),
            CkbInvoiceStatus::Received,
        )
        .with_preimage(payment_hash, preimage)
        .with_channel_state(coop_closed_state)
        .with_channel_state(open_state.clone())
        .with_hold_tlc(payment_hash, ch_closed, 0)
        .with_hold_tlc(payment_hash, ch_open, 1);
    assert!(
        SettleTlcSetCommand::new_received_hold_tlc_set(payment_hash, &store_coop)
            .run()
            .is_empty()
    );

    let mut failed_closed_state = closed_state.clone();
    failed_closed_state.tlc_state.received_tlcs.tlcs[0].removed_reason =
        Some(RemoveTlcReason::RemoveTlcFail(TlcErrPacket::new(
            TlcErr::new(TlcErrorCode::HoldTlcTimeout),
            &TEST_SHARED_SECRET,
        )));
    let store_failed_closed = MockStore::new()
        .with_invoice(
            create_test_invoice(payment_hash, Some(1000), true),
            CkbInvoiceStatus::Received,
        )
        .with_preimage(payment_hash, preimage)
        .with_channel_state(failed_closed_state)
        .with_channel_state(open_state.clone())
        .with_hold_tlc(payment_hash, ch_closed, 0)
        .with_hold_tlc(payment_hash, ch_open, 1);
    assert!(
        SettleTlcSetCommand::new_received_hold_tlc_set(payment_hash, &store_failed_closed)
            .run()
            .is_empty()
    );

    // Case 5: A closed awaiting-onchain TLC whose watchtower on-chain settlement record already
    // proves timeout without preimage (while `removed_reason` is still `None` before ChannelActor
    // reconciles) must NOT count toward fulfillment.
    let store_onchain_timed_out = MockStore::new()
        .with_invoice(
            create_test_invoice(payment_hash, Some(1000), true),
            CkbInvoiceStatus::Received,
        )
        .with_preimage(payment_hash, preimage)
        .with_channel_state(closed_state.clone())
        .with_channel_state(open_state.clone())
        .with_hold_tlc(payment_hash, ch_closed, 0)
        .with_hold_tlc(payment_hash, ch_open, 1)
        .with_onchain_settled(
            ch_closed,
            TLCId::Received(0),
            payment_hash,
            HashAlgorithm::CkbHash,
        );
    assert!(
        SettleTlcSetCommand::new_received_hold_tlc_set(payment_hash, &store_onchain_timed_out)
            .run()
            .is_empty(),
        "on-chain timed-out closed TLC must not count toward MPP fulfillment"
    );

    // Case 6: An already-expired closed awaiting-onchain TLC with `removed_reason: None` and no
    // on-chain fulfillment proof must NOT count toward fulfillment; if it DOES have an on-chain
    // fulfillment proof with the valid preimage, it still counts.
    let mut expired_closed_state = closed_state;
    expired_closed_state.tlc_state.received_tlcs.tlcs[0].expiry =
        now_timestamp_as_millis_u64().saturating_sub(1);
    let store_expired_unfulfilled = MockStore::new()
        .with_invoice(
            create_test_invoice(payment_hash, Some(1000), true),
            CkbInvoiceStatus::Received,
        )
        .with_preimage(payment_hash, preimage)
        .with_channel_state(expired_closed_state.clone())
        .with_channel_state(open_state.clone())
        .with_hold_tlc(payment_hash, ch_closed, 0)
        .with_hold_tlc(payment_hash, ch_open, 1);
    assert!(
        SettleTlcSetCommand::new_received_hold_tlc_set(payment_hash, &store_expired_unfulfilled)
            .run()
            .is_empty(),
        "expired unfulfilled closed TLC must not count toward MPP fulfillment"
    );

    let store_expired_onchain_fulfilled = MockStore::new()
        .with_invoice(
            create_test_invoice(payment_hash, Some(1000), true),
            CkbInvoiceStatus::Received,
        )
        .with_preimage(payment_hash, preimage)
        .with_channel_state(expired_closed_state)
        .with_channel_state(open_state)
        .with_hold_tlc(payment_hash, ch_closed, 0)
        .with_hold_tlc(payment_hash, ch_open, 1)
        .with_onchain_preimage(
            ch_closed,
            TLCId::Received(0),
            payment_hash,
            HashAlgorithm::CkbHash,
            preimage,
        );
    let settlements_onchain_fulfilled = SettleTlcSetCommand::new_received_hold_tlc_set(
        payment_hash,
        &store_expired_onchain_fulfilled,
    )
    .run();
    assert_eq!(settlements_onchain_fulfilled.len(), 1);
    assert_eq!(settlements_onchain_fulfilled[0].channel_id(), ch_open);
    assert!(is_fulfill_settlement(&settlements_onchain_fulfilled[0]));
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn test_partial_mpp_received_invoice_expires_after_sibling_timeout_and_restart() {
    let dir = crate::TempDir::new("test-partial-mpp-received-expiry");
    let store = crate::store::open_store(&dir).expect("open store");
    let past_expiry = now_timestamp_as_millis_u64().saturating_sub(1);
    let future_expiry = now_timestamp_as_millis_u64() + 1_000_000;

    // Case 1: Unexpired MPP invoices (fixed-amount and amountless) that lose a sibling shard
    // leaving an underfunded Received invoice must expire immediately — new inbound TLCs are
    // rejected once status != Open, so keeping them Received would let settle_invoice leak the
    // preimage for an underpaid invoice.
    for amount in [Some(1000u128), None] {
        let payment_hash = gen_rand_sha256_hash();
        let invoice = create_test_invoice(payment_hash, amount, true);
        assert!(!invoice.is_expired());
        store.insert_invoice(invoice, None).unwrap();
        store
            .update_invoice_status(&payment_hash, CkbInvoiceStatus::Received)
            .unwrap();

        let ch_timed_out = gen_rand_sha256_hash();
        let mut timed_out_state =
            create_test_channel_state_with_tlc(ch_timed_out, 0, 400, payment_hash, Some(1000));
        timed_out_state.tlc_state.received_tlcs.tlcs[0].expiry = past_expiry;
        timed_out_state
            .sign_test_bootstrap_v2()
            .expect("signed V2 fixture");
        store.insert_channel_actor_state_for_test(timed_out_state);
        store.insert_payment_hold_tlc(
            payment_hash,
            HoldTlc {
                channel_id: ch_timed_out,
                tlc_id: 0,
                hold_expire_at: past_expiry,
            },
        );

        let ch_live = gen_rand_sha256_hash();
        let mut live_state =
            create_test_channel_state_with_tlc(ch_live, 1, 600, payment_hash, Some(1000));
        live_state.tlc_state.received_tlcs.tlcs[0].expiry = future_expiry;
        live_state
            .sign_test_bootstrap_v2()
            .expect("signed V2 fixture");
        store.insert_channel_actor_state_for_test(live_state);
        store.insert_payment_hold_tlc(
            payment_hash,
            HoldTlc {
                channel_id: ch_live,
                tlc_id: 1,
                hold_expire_at: future_expiry,
            },
        );

        assert!(expire_received_invoice_if_unfulfillable(
            &store,
            payment_hash
        ));
        assert_eq!(
            store.get_invoice_status(&payment_hash),
            Some(CkbInvoiceStatus::Expired)
        );
    }

    // Case 2: Restart reconciliation expires underfunded partial MPP invoices while keeping
    // fully-funded MPP Received invoices intact.
    let restart_partial_hash = gen_rand_sha256_hash();
    let restart_partial_invoice = create_test_invoice(restart_partial_hash, Some(1000), true);
    store.insert_invoice(restart_partial_invoice, None).unwrap();
    store
        .update_invoice_status(&restart_partial_hash, CkbInvoiceStatus::Received)
        .unwrap();
    let ch_partial = gen_rand_sha256_hash();
    let mut partial_state =
        create_test_channel_state_with_tlc(ch_partial, 2, 600, restart_partial_hash, Some(1000));
    partial_state.tlc_state.received_tlcs.tlcs[0].expiry = future_expiry;
    partial_state
        .sign_test_bootstrap_v2()
        .expect("signed V2 fixture");
    store.insert_channel_actor_state_for_test(partial_state);
    store.insert_payment_hold_tlc(
        restart_partial_hash,
        HoldTlc {
            channel_id: ch_partial,
            tlc_id: 2,
            hold_expire_at: future_expiry,
        },
    );

    let restart_full_hash = gen_rand_sha256_hash();
    let restart_full_invoice = create_test_invoice(restart_full_hash, Some(1000), true);
    store.insert_invoice(restart_full_invoice, None).unwrap();
    store
        .update_invoice_status(&restart_full_hash, CkbInvoiceStatus::Received)
        .unwrap();
    for (tlc_id, amt) in [(3u64, 400u128), (4u64, 600u128)] {
        let ch_id = gen_rand_sha256_hash();
        let mut st =
            create_test_channel_state_with_tlc(ch_id, tlc_id, amt, restart_full_hash, Some(1000));
        st.tlc_state.received_tlcs.tlcs[0].expiry = future_expiry;
        st.sign_test_bootstrap_v2().expect("signed V2 fixture");
        store.insert_channel_actor_state_for_test(st);
        store.insert_payment_hold_tlc(
            restart_full_hash,
            HoldTlc {
                channel_id: ch_id,
                tlc_id,
                hold_expire_at: future_expiry,
            },
        );
    }

    drop(store);
    let store = crate::store::open_store(&dir).expect("reopen store");
    let expired = reconcile_received_invoices_expiry(&store);
    assert_eq!(expired, vec![restart_partial_hash]);
    assert_eq!(
        store.get_invoice_status(&restart_partial_hash),
        Some(CkbInvoiceStatus::Expired)
    );
    assert_eq!(
        store.get_invoice_status(&restart_full_hash),
        Some(CkbInvoiceStatus::Received)
    );
}

#[cfg(not(target_arch = "wasm32"))]
#[tokio::test]
async fn test_network_startup_expires_received_invoice_without_holds() {
    let mut node = crate::tests::NetworkNode::new_with_node_name("startup-expire-received").await;
    node.stop().await;

    let payment_hash = gen_rand_sha256_hash();
    let invoice = create_test_invoice(payment_hash, Some(1000), false);
    node.store.insert_invoice(invoice, None).unwrap();
    node.store
        .update_invoice_status(&payment_hash, CkbInvoiceStatus::Received)
        .unwrap();
    assert!(
        node.store.get_node_hold_tlcs().is_empty(),
        "test requires empty hold_tlcs so startup takes the no-holds recovery path"
    );

    node.start().await;
    assert_eq!(
        node.store.get_invoice_status(&payment_hash),
        Some(CkbInvoiceStatus::Expired)
    );
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn test_insert_channel_actor_state_atomically_stages_pending_hold_tlcs() {
    use fiber_types::PendingNotifySettleTlc;

    let dir = crate::TempDir::new("test-atomic-insert-channel-hold-tlcs");
    let store = crate::store::open_store(&dir).expect("open store");

    let channel_id = gen_rand_sha256_hash();
    let payment_hash = gen_rand_sha256_hash();
    let hold_expire_at = now_timestamp_as_millis_u64() + 1_000_000;
    let mut state =
        create_test_channel_state_with_tlc(channel_id, 7, 1000, payment_hash, Some(1000));
    state.sign_test_bootstrap_v2().expect("signed V2 fixture");
    // Seed fixed + mutable records first, matching an established channel.
    store.insert_channel_actor_state_for_test(state.clone());
    assert!(store.get_payment_hold_tlcs(payment_hash).is_empty());

    // Simulate a mid-turn save directly calling `insert_channel_actor_state` while
    // `pending_notify_settle_tlcs` is still queued (before end-of-turn `handle()` drains it).
    state
        .pending_notify_settle_tlcs
        .push(PendingNotifySettleTlc {
            payment_hash,
            tlc_id: 7,
            hold_expire_at: Some(hold_expire_at),
        });
    store.insert_channel_actor_state(state.clone());
    // Repeated mid-turn save must be idempotent.
    store.insert_channel_actor_state(state.clone());

    // Simulate crash & reopen before end-of-turn `handle()` ever runs.
    drop(store);
    let store = crate::store::open_store(&dir).expect("reopen store after mid-turn save");
    let holds = store.get_payment_hold_tlcs(payment_hash);
    assert_eq!(holds.len(), 1);
    assert_eq!(holds[0].channel_id, channel_id);
    assert_eq!(holds[0].tlc_id, 7);
    assert_eq!(holds[0].hold_expire_at, hold_expire_at);

    // Same-turn add + remove: delete must win over put in the same write batch.
    state.pending_removed_hold_tlcs.push((payment_hash, 7));
    store.insert_channel_actor_state(state.clone());

    drop(store);
    let store = crate::store::open_store(&dir).expect("reopen store after atomic remove");
    assert!(store.get_payment_hold_tlcs(payment_hash).is_empty());
}

#[test]
fn test_expire_received_invoice_matches_channel_check_interval_cutoff() {
    use crate::fiber::channel::is_received_tlc_claimable_offchain;
    use crate::fiber::config::MILLI_SECONDS_PER_EPOCH;
    use crate::fiber::network::CHECK_CHANNELS_INTERVAL;
    use ckb_types::core::EpochNumberWithFraction;

    // Use a nonzero commitment_delay_epoch (30.5 epochs) and compute the expected off-chain cutoff
    // independently: `now + (2/3 * 30.5 * MILLI_SECONDS_PER_EPOCH) + CHECK_CHANNELS_INTERVAL`.
    // Omitting the commitment_delay_epoch term would shift the cutoff down by > 40s (in test mode)
    // and make `just_before_cutoff` appear claimable, failing this test.
    let commitment_delay_epoch = EpochNumberWithFraction::new(30, 1, 2).full_value();
    let expected_delay_ms = ((30.0 + 0.5) * MILLI_SECONDS_PER_EPOCH as f64 * 2.0 / 3.0) as u64;
    assert!(expected_delay_ms > 10_000);
    let check_interval_ms = CHECK_CHANNELS_INTERVAL.as_millis() as u64;

    let fixed_now = 1_700_000_000_000u64;
    let fixed_cutoff = fixed_now + expected_delay_ms + check_interval_ms;
    assert!(
        !is_received_tlc_claimable_offchain(commitment_delay_epoch, fixed_cutoff - 1, fixed_now),
        "1ms before independently calculated cutoff must be unclaimable"
    );
    assert!(
        is_received_tlc_claimable_offchain(commitment_delay_epoch, fixed_cutoff, fixed_now),
        "exactly at independently calculated cutoff must be claimable"
    );

    let store = MockStore::new();
    let payment_hash = gen_rand_sha256_hash();
    let invoice = create_test_invoice(payment_hash, Some(1000), false);
    store.insert_invoice(invoice, None).unwrap();
    store
        .update_invoice_status(&payment_hash, CkbInvoiceStatus::Received)
        .unwrap();

    let channel_id = gen_rand_sha256_hash();
    let mut state = create_test_channel_state_with_tlc(channel_id, 0, 1000, payment_hash, None);
    state.commitment_delay_epoch = commitment_delay_epoch;
    let now = now_timestamp_as_millis_u64();
    let expected_cutoff = now + expected_delay_ms + check_interval_ms;
    // Place tlc.expiry just before the cutoff (still well inside `(now + delay, expected_cutoff)`):
    // ChannelActor::maintain_expiring_received_tlcs would fail this TLC with ExpiryTooSoon, so
    // expire_received_invoice_if_unfulfillable must also treat it as unclaimable and expire it.
    let just_before_cutoff = expected_cutoff - 1_000;
    assert!(!is_received_tlc_claimable_offchain(
        commitment_delay_epoch,
        just_before_cutoff,
        now
    ));

    state.tlc_state.received_tlcs.tlcs[0].expiry = just_before_cutoff;
    store.insert_channel_actor_state(state.clone());
    store.insert_payment_hold_tlc(
        payment_hash,
        HoldTlc {
            channel_id,
            tlc_id: 0,
            hold_expire_at: just_before_cutoff,
        },
    );

    assert!(expire_received_invoice_if_unfulfillable(
        &store,
        payment_hash
    ));
    assert_eq!(
        store.get_invoice_status(&payment_hash),
        Some(CkbInvoiceStatus::Expired)
    );

    // Control: at/after the cutoff (+small buffer for wall-clock execution) remains claimable
    // and stays Received.
    let safe_hash = gen_rand_sha256_hash();
    let safe_invoice = create_test_invoice(safe_hash, Some(1000), false);
    store.insert_invoice(safe_invoice, None).unwrap();
    store
        .update_invoice_status(&safe_hash, CkbInvoiceStatus::Received)
        .unwrap();
    let safe_ch = gen_rand_sha256_hash();
    let mut safe_state = create_test_channel_state_with_tlc(safe_ch, 1, 1000, safe_hash, None);
    safe_state.commitment_delay_epoch = commitment_delay_epoch;
    let safe_expiry = expected_cutoff + 5_000;
    assert!(is_received_tlc_claimable_offchain(
        commitment_delay_epoch,
        safe_expiry,
        now
    ));
    safe_state.tlc_state.received_tlcs.tlcs[0].expiry = safe_expiry;
    store.insert_channel_actor_state(safe_state);
    store.insert_payment_hold_tlc(
        safe_hash,
        HoldTlc {
            channel_id: safe_ch,
            tlc_id: 1,
            hold_expire_at: safe_expiry,
        },
    );
    assert!(!expire_received_invoice_if_unfulfillable(&store, safe_hash));
    assert_eq!(
        store.get_invoice_status(&safe_hash),
        Some(CkbInvoiceStatus::Received)
    );
}

#[test]
fn test_expiring_received_tlc_claim_preimage_toctou_and_negative_controls() {
    use crate::fiber::channel::expiring_received_tlc_claim_preimage;
    use ckb_types::packed::Script;
    use fiber_types::AppliedFlags;

    let store = MockStore::new();
    let preimage = gen_rand_sha256_hash();
    let payment_hash: Hash256 = HashAlgorithm::CkbHash.hash(preimage).into();
    let invoice = create_test_invoice(payment_hash, Some(1000), true);
    store.insert_invoice(invoice, Some(preimage)).unwrap();
    store.insert_preimage(payment_hash, preimage);
    store
        .update_invoice_status(&payment_hash, CkbInvoiceStatus::Received)
        .unwrap();

    let channel_id = gen_rand_sha256_hash();
    let base_state =
        create_test_channel_state_with_tlc(channel_id, 0, 1000, payment_hash, Some(1000));
    store.insert_payment_hold_tlc(
        payment_hash,
        HoldTlc {
            channel_id,
            tlc_id: 0,
            hold_expire_at: now_timestamp_as_millis_u64() + 10_000,
        },
    );

    // Positive: Received + eligible + in payment_hold_tlcs + valid preimage -> protected.
    assert_eq!(
        expiring_received_tlc_claim_preimage(
            &store,
            &base_state,
            &base_state.tlc_state.received_tlcs.tlcs[0]
        ),
        Some(preimage)
    );

    // Negative 1: Open invoice (e.g., partial regular MPP shard) must NOT force-close/claim.
    store
        .update_invoice_status(&payment_hash, CkbInvoiceStatus::Open)
        .unwrap();
    assert_eq!(
        expiring_received_tlc_claim_preimage(
            &store,
            &base_state,
            &base_state.tlc_state.received_tlcs.tlcs[0]
        ),
        None
    );

    // Negative 2: Paid / Cancelled / Expired invoices must NOT force-close/claim.
    for status in [
        CkbInvoiceStatus::Paid,
        CkbInvoiceStatus::Cancelled,
        CkbInvoiceStatus::Expired,
    ] {
        store.update_invoice_status(&payment_hash, status).unwrap();
        assert_eq!(
            expiring_received_tlc_claim_preimage(
                &store,
                &base_state,
                &base_state.tlc_state.received_tlcs.tlcs[0]
            ),
            None
        );
    }

    // Restore Received for remaining negative controls.
    store
        .update_invoice_status(&payment_hash, CkbInvoiceStatus::Received)
        .unwrap();

    // Negative 3: Forwarding TLC must never use global store preimage.
    let mut forwarding_state = base_state.clone();
    forwarding_state.tlc_state.received_tlcs.tlcs[0].forwarding_tlc =
        Some((gen_rand_sha256_hash(), 99));
    assert_eq!(
        expiring_received_tlc_claim_preimage(
            &store,
            &forwarding_state,
            &forwarding_state.tlc_state.received_tlcs.tlcs[0]
        ),
        None
    );

    // Negative 4: Unapplied (!AppliedFlags::ADD) TLC must NOT force-close.
    let mut unapplied_state = base_state.clone();
    unapplied_state.tlc_state.received_tlcs.tlcs[0].applied_flags = AppliedFlags::empty();
    assert_eq!(
        expiring_received_tlc_claim_preimage(
            &store,
            &unapplied_state,
            &unapplied_state.tlc_state.received_tlcs.tlcs[0]
        ),
        None
    );

    // Negative 5: Wrong asset (UDT mismatch) must NOT force-close.
    let mut wrong_asset_state = base_state.clone();
    wrong_asset_state.funding_udt_type_script = Some(Script::default());
    assert_eq!(
        expiring_received_tlc_claim_preimage(
            &store,
            &wrong_asset_state,
            &wrong_asset_state.tlc_state.received_tlcs.tlcs[0]
        ),
        None
    );

    // Negative 6: Competing TLC not in payment_hold_tlcs must NOT force-close.
    store.remove_payment_hold_tlc(&payment_hash, &channel_id, 0);
    assert_eq!(
        expiring_received_tlc_claim_preimage(
            &store,
            &base_state,
            &base_state.tlc_state.received_tlcs.tlcs[0]
        ),
        None
    );
}

#[test]
fn test_onchain_tlc_claimability_enforces_whole_second_safety_margin() {
    use fiber_types::CloseFlags;

    // Exact whole-second truncation & overflow boundaries.
    let fixed_now = 1_000_500u64;
    let margin = onchain_tlc_claim_safety_margin_default_ms();
    let cutoff_secs = fixed_now.saturating_add(margin).div_ceil(1000);
    assert!(!is_unresolved_onchain_tlc_claimable(
        cutoff_secs * 1000 + 999,
        fixed_now
    ));
    assert!(is_unresolved_onchain_tlc_claimable(
        (cutoff_secs + 1) * 1000,
        fixed_now
    ));
    assert!(!is_unresolved_onchain_tlc_claimable(0, fixed_now));
    assert!(!is_unresolved_onchain_tlc_claimable(u64::MAX, u64::MAX));

    let now = now_timestamp_as_millis_u64();
    // Sub-second / inside safety margin must never be treated as claimable on-chain.
    assert!(!is_unresolved_onchain_tlc_claimable(now + 500, now));
    assert!(!is_unresolved_onchain_tlc_claimable(now + margin, now));

    // Verify both Open->Received (`onchain_complete`) and `expire_received_invoice_if_unfulfillable`
    // reject a force-closed awaiting-onchain TLC inside the safety margin.
    let store = MockStore::new();
    let payment_hash = gen_rand_sha256_hash();
    let invoice = create_test_invoice(payment_hash, Some(1000), false);
    store.insert_invoice(invoice, None).unwrap();

    let ch_closed = gen_rand_sha256_hash();
    let mut closed_state =
        create_test_channel_state_with_tlc(ch_closed, 0, 1000, payment_hash, None);
    closed_state.state = ChannelState::Closed(CloseFlags::WAITING_ONCHAIN_SETTLEMENT);
    closed_state.tlc_state.received_tlcs.tlcs[0].expiry = now + 500;
    store.insert_channel_actor_state(closed_state.clone());

    // Open invoice must NOT transition to Received via `onchain_complete` when margin is violated.
    let cmd = SettleTlcSetCommand::new(payment_hash, vec![], &store);
    let _ = cmd.run();
    assert_eq!(
        store.get_invoice_status(&payment_hash),
        Some(CkbInvoiceStatus::Open)
    );

    // Already-Received invoice must expire when its only on-chain TLC is inside the margin.
    store
        .update_invoice_status(&payment_hash, CkbInvoiceStatus::Received)
        .unwrap();
    assert!(expire_received_invoice_if_unfulfillable(
        &store,
        payment_hash
    ));
    assert_eq!(
        store.get_invoice_status(&payment_hash),
        Some(CkbInvoiceStatus::Expired)
    );

    // Positive control: an on-chain TLC safely beyond the margin transitions Open -> Received
    // via `onchain_complete` AND keeps the Received invoice claimable.
    let safe_hash = gen_rand_sha256_hash();
    let safe_invoice = create_test_invoice(safe_hash, Some(1000), false);
    store.insert_invoice(safe_invoice, None).unwrap();
    let ch_safe = gen_rand_sha256_hash();
    let mut safe_state = create_test_channel_state_with_tlc(ch_safe, 1, 1000, safe_hash, None);
    safe_state.state = ChannelState::Closed(CloseFlags::WAITING_ONCHAIN_SETTLEMENT);
    safe_state.tlc_state.received_tlcs.tlcs[0].expiry = now + margin + 60_000;
    store.insert_channel_actor_state(safe_state);
    let cmd_safe = SettleTlcSetCommand::new(safe_hash, vec![], &store);
    let _ = cmd_safe.run();
    assert_eq!(
        store.get_invoice_status(&safe_hash),
        Some(CkbInvoiceStatus::Received)
    );
    assert!(!expire_received_invoice_if_unfulfillable(&store, safe_hash));
    assert_eq!(
        store.get_invoice_status(&safe_hash),
        Some(CkbInvoiceStatus::Received)
    );
}

#[test]
fn test_onchain_tlc_claimability_respects_configured_watchtower_interval() {
    use crate::fiber::settle_tlc_set_command::{
        expire_received_invoice_if_unfulfillable_with_options,
        is_unresolved_onchain_tlc_claimable_with_interval, onchain_tlc_claim_safety_margin_ms,
        SettleTlcOptions,
    };
    use fiber_types::CloseFlags;

    let interval_secs = 600u64; // 10-minute watchtower polling interval
    let seven_minutes_ms = 7 * 60 * 1000u64;
    let now = now_timestamp_as_millis_u64();
    let seven_min_expiry = now + seven_minutes_ms;

    // With a 600s watchtower interval, an already-mature TLC with 7 minutes left is unclaimable
    // (even though the default 60s interval's 5-minute margin would have accepted it).
    assert!(!is_unresolved_onchain_tlc_claimable_with_interval(
        seven_min_expiry,
        now,
        interval_secs
    ));
    // A 0s watchtower interval (never check) always treats unresolved on-chain TLCs as unclaimable.
    assert!(!is_unresolved_onchain_tlc_claimable_with_interval(
        now + 24 * 3600 * 1000,
        now,
        0
    ));

    let store = MockStore::new();
    let payment_hash = gen_rand_sha256_hash();
    let invoice = create_test_invoice(payment_hash, Some(1000), false);
    store.insert_invoice(invoice, None).unwrap();

    let ch_closed = gen_rand_sha256_hash();
    let mut closed_state =
        create_test_channel_state_with_tlc(ch_closed, 0, 1000, payment_hash, None);
    closed_state.state = ChannelState::Closed(CloseFlags::WAITING_ONCHAIN_SETTLEMENT);
    closed_state.tlc_state.received_tlcs.tlcs[0].expiry = seven_min_expiry;
    store.insert_channel_actor_state(closed_state);

    // Open invoice must NOT transition to Received via `onchain_complete`.
    let options = SettleTlcOptions {
        watchtower_check_interval_secs: interval_secs,
        ..default_settle_tlc_options()
    };
    let cmd = SettleTlcSetCommand::new_hold_tlc_set_with_options(
        payment_hash,
        &store,
        false,
        options.clone(),
    );
    let _ = cmd.run();
    assert_eq!(
        store.get_invoice_status(&payment_hash),
        Some(CkbInvoiceStatus::Open)
    );

    // Already-Received invoice must expire under the 600s watchtower interval.
    store
        .update_invoice_status(&payment_hash, CkbInvoiceStatus::Received)
        .unwrap();
    assert!(expire_received_invoice_if_unfulfillable_with_options(
        &store,
        payment_hash,
        &options,
    ));
    assert_eq!(
        store.get_invoice_status(&payment_hash),
        Some(CkbInvoiceStatus::Expired)
    );

    // Positive control: an on-chain TLC beyond the 600s interval's safety margin remains claimable.
    let safe_hash = gen_rand_sha256_hash();
    let safe_invoice = create_test_invoice(safe_hash, Some(1000), false);
    store.insert_invoice(safe_invoice, None).unwrap();
    let ch_safe = gen_rand_sha256_hash();
    let mut safe_state = create_test_channel_state_with_tlc(ch_safe, 1, 1000, safe_hash, None);
    safe_state.state = ChannelState::Closed(CloseFlags::WAITING_ONCHAIN_SETTLEMENT);
    safe_state.tlc_state.received_tlcs.tlcs[0].expiry =
        now + onchain_tlc_claim_safety_margin_ms(interval_secs) + 60_000;
    store.insert_channel_actor_state(safe_state);

    let cmd_safe = SettleTlcSetCommand::new_hold_tlc_set_with_options(
        safe_hash,
        &store,
        false,
        options.clone(),
    );
    let _ = cmd_safe.run();
    assert_eq!(
        store.get_invoice_status(&safe_hash),
        Some(CkbInvoiceStatus::Received)
    );
    assert!(!expire_received_invoice_if_unfulfillable_with_options(
        &store, safe_hash, &options,
    ));
    assert_eq!(
        store.get_invoice_status(&safe_hash),
        Some(CkbInvoiceStatus::Received)
    );
}

#[test]
fn test_mixed_live_and_external_mpp_total_amount_consistency_and_zero_amount_rejected() {
    use fiber_types::CloseFlags;

    let now = now_timestamp_as_millis_u64();
    let future_expiry = now + 10_000_000;

    // Case 1: Amountless MPP invoice with 1 live shard declaring total=1000 and 1 force-closed
    // external shard declaring total=500 must reject live shards as inconsistent instead of
    // combining mismatched total_amounts.
    let payment_hash = gen_rand_sha256_hash();
    let invoice = create_test_invoice(payment_hash, None, true);
    let ch_closed = gen_rand_sha256_hash();
    let mut closed_state =
        create_test_channel_state_with_tlc(ch_closed, 0, 500, payment_hash, Some(500));
    closed_state.state = ChannelState::Closed(CloseFlags::WAITING_ONCHAIN_SETTLEMENT);
    closed_state.tlc_state.received_tlcs.tlcs[0].expiry = future_expiry;

    let ch_open = gen_rand_sha256_hash();
    let mut open_state =
        create_test_channel_state_with_tlc(ch_open, 1, 500, payment_hash, Some(1000));
    open_state.tlc_state.received_tlcs.tlcs[0].expiry = future_expiry;

    let store = MockStore::new()
        .with_invoice(invoice, CkbInvoiceStatus::Open)
        .with_channel_state(closed_state)
        .with_channel_state(open_state);
    let settlements = SettleTlcSetCommand::new(payment_hash, vec![(ch_open, 1)], &store).run();
    assert_eq!(settlements.len(), 1);
    assert!(!is_fulfill_settlement(&settlements[0]));
    assert_eq!(
        store.get_invoice_status(&payment_hash),
        Some(CkbInvoiceStatus::Open)
    );

    // Case 2: onchain_complete must NOT transition Open -> Received when total_amount == Some(0).
    let zero_hash = gen_rand_sha256_hash();
    let zero_invoice = create_test_invoice(zero_hash, None, true);
    let ch_zero = gen_rand_sha256_hash();
    let mut zero_state = create_test_channel_state_with_tlc(ch_zero, 2, 0, zero_hash, Some(0));
    zero_state.state = ChannelState::Closed(CloseFlags::WAITING_ONCHAIN_SETTLEMENT);
    zero_state.tlc_state.received_tlcs.tlcs[0].expiry = future_expiry;
    let zero_store = MockStore::new()
        .with_invoice(zero_invoice, CkbInvoiceStatus::Open)
        .with_channel_state(zero_state);
    let _ = SettleTlcSetCommand::new(zero_hash, vec![], &zero_store).run();
    assert_eq!(
        zero_store.get_invoice_status(&zero_hash),
        Some(CkbInvoiceStatus::Open)
    );
}

#[test]
fn test_onchain_fulfilled_invoice_reconciles_unapplied_announce_wait_ack_tlc() {
    use crate::fiber::settle_tlc_set_command::SettleOnChainFulfilledInvoiceCommand;
    use fiber_types::{AppliedFlags, RemoveTlcFulfill, RemoveTlcReason};

    let preimage = gen_rand_sha256_hash();
    let payment_hash: Hash256 = HashAlgorithm::CkbHash.hash(preimage).into();
    let invoice = create_test_invoice(payment_hash, Some(1000), false);
    let channel_id = gen_rand_sha256_hash();
    let mut state = create_test_channel_state_with_tlc(channel_id, 0, 1000, payment_hash, None);
    // Simulate a TLC that went on-chain in AnnounceWaitAck before off-chain AppliedFlags::ADD
    // was set, and was reconciled as fulfilled on-chain with the valid preimage.
    state.tlc_state.received_tlcs.tlcs[0].applied_flags = AppliedFlags::empty();
    state.tlc_state.received_tlcs.tlcs[0].removed_reason =
        Some(RemoveTlcReason::RemoveTlcFulfill(RemoveTlcFulfill {
            payment_preimage: preimage,
        }));

    let store = MockStore::new()
        .with_invoice(invoice, CkbInvoiceStatus::Received)
        .with_channel_state(state)
        .with_onchain_preimage(
            channel_id,
            TLCId::Received(0),
            payment_hash,
            HashAlgorithm::CkbHash,
            preimage,
        );
    assert!(SettleOnChainFulfilledInvoiceCommand::new(payment_hash, &store).run());
    assert_eq!(
        store.get_invoice_status(&payment_hash),
        Some(CkbInvoiceStatus::Paid)
    );
}

#[test]
fn test_expire_received_invoice_rejects_inconsistent_mpp_total_amount_and_zero_amount() {
    let now = now_timestamp_as_millis_u64();
    let future_expiry = now + 10_000_000;
    let hold_expire_at = now + 60_000;

    // Positive control: two open hold shards with matching total_amount = Some(1000) summing to
    // 1000 must keep the Received invoice claimable (proving the hold_tlc wiring is non-vacuous).
    let hash_ok = gen_rand_sha256_hash();
    let invoice_ok = create_test_invoice(hash_ok, Some(1000), true);
    let ch_ok1 = gen_rand_sha256_hash();
    let mut s_ok1 = create_test_channel_state_with_tlc(ch_ok1, 0, 500, hash_ok, Some(1000));
    s_ok1.tlc_state.received_tlcs.tlcs[0].expiry = future_expiry;
    let ch_ok2 = gen_rand_sha256_hash();
    let mut s_ok2 = create_test_channel_state_with_tlc(ch_ok2, 1, 500, hash_ok, Some(1000));
    s_ok2.tlc_state.received_tlcs.tlcs[0].expiry = future_expiry;
    let store_ok = MockStore::new()
        .with_invoice(invoice_ok, CkbInvoiceStatus::Received)
        .with_channel_state(s_ok1)
        .with_channel_state(s_ok2);
    store_ok.insert_payment_hold_tlc(
        hash_ok,
        HoldTlc {
            channel_id: ch_ok1,
            tlc_id: 0,
            hold_expire_at,
        },
    );
    store_ok.insert_payment_hold_tlc(
        hash_ok,
        HoldTlc {
            channel_id: ch_ok2,
            tlc_id: 1,
            hold_expire_at,
        },
    );
    assert!(!expire_received_invoice_if_unfulfillable(
        &store_ok, hash_ok
    ));
    assert_eq!(
        store_ok.get_invoice_status(&hash_ok),
        Some(CkbInvoiceStatus::Received)
    );

    // Case 1: Fixed-amount MPP invoice with shards declaring mismatched total_amounts (1000 vs 2000)
    // must be expired rather than treated as claimable.
    let hash_fixed = gen_rand_sha256_hash();
    let invoice_fixed = create_test_invoice(hash_fixed, Some(1000), true);
    let ch1 = gen_rand_sha256_hash();
    let mut s1 = create_test_channel_state_with_tlc(ch1, 0, 500, hash_fixed, Some(1000));
    s1.tlc_state.received_tlcs.tlcs[0].expiry = future_expiry;
    let ch2 = gen_rand_sha256_hash();
    let mut s2 = create_test_channel_state_with_tlc(ch2, 1, 500, hash_fixed, Some(2000));
    s2.tlc_state.received_tlcs.tlcs[0].expiry = future_expiry;
    let store_fixed = MockStore::new()
        .with_invoice(invoice_fixed, CkbInvoiceStatus::Received)
        .with_channel_state(s1)
        .with_channel_state(s2);
    store_fixed.insert_payment_hold_tlc(
        hash_fixed,
        HoldTlc {
            channel_id: ch1,
            tlc_id: 0,
            hold_expire_at,
        },
    );
    store_fixed.insert_payment_hold_tlc(
        hash_fixed,
        HoldTlc {
            channel_id: ch2,
            tlc_id: 1,
            hold_expire_at,
        },
    );
    assert!(expire_received_invoice_if_unfulfillable(
        &store_fixed,
        hash_fixed
    ));
    assert_eq!(
        store_fixed.get_invoice_status(&hash_fixed),
        Some(CkbInvoiceStatus::Expired)
    );

    // Case 2: Amountless MPP invoice with mismatched total_amounts (None vs Some(500)) must expire.
    let hash_amountless = gen_rand_sha256_hash();
    let invoice_amountless = create_test_invoice(hash_amountless, None, true);
    let ch3 = gen_rand_sha256_hash();
    let mut s3 = create_test_channel_state_with_tlc(ch3, 0, 500, hash_amountless, None);
    s3.tlc_state.received_tlcs.tlcs[0].expiry = future_expiry;
    let ch4 = gen_rand_sha256_hash();
    let mut s4 = create_test_channel_state_with_tlc(ch4, 1, 500, hash_amountless, Some(500));
    s4.tlc_state.received_tlcs.tlcs[0].expiry = future_expiry;
    let store_amountless = MockStore::new()
        .with_invoice(invoice_amountless, CkbInvoiceStatus::Received)
        .with_channel_state(s3)
        .with_channel_state(s4);
    store_amountless.insert_payment_hold_tlc(
        hash_amountless,
        HoldTlc {
            channel_id: ch3,
            tlc_id: 0,
            hold_expire_at,
        },
    );
    store_amountless.insert_payment_hold_tlc(
        hash_amountless,
        HoldTlc {
            channel_id: ch4,
            tlc_id: 1,
            hold_expire_at,
        },
    );
    assert!(expire_received_invoice_if_unfulfillable(
        &store_amountless,
        hash_amountless
    ));
    assert_eq!(
        store_amountless.get_invoice_status(&hash_amountless),
        Some(CkbInvoiceStatus::Expired)
    );

    // Case 3: Amountless MPP invoice whose shards declare total_amount = Some(0) must expire.
    let hash_zero = gen_rand_sha256_hash();
    let invoice_zero = create_test_invoice(hash_zero, None, true);
    let ch5 = gen_rand_sha256_hash();
    let mut s5 = create_test_channel_state_with_tlc(ch5, 0, 0, hash_zero, Some(0));
    s5.tlc_state.received_tlcs.tlcs[0].expiry = future_expiry;
    let store_zero = MockStore::new()
        .with_invoice(invoice_zero, CkbInvoiceStatus::Received)
        .with_channel_state(s5);
    store_zero.insert_payment_hold_tlc(
        hash_zero,
        HoldTlc {
            channel_id: ch5,
            tlc_id: 0,
            hold_expire_at,
        },
    );
    assert!(expire_received_invoice_if_unfulfillable(
        &store_zero,
        hash_zero
    ));
    assert_eq!(
        store_zero.get_invoice_status(&hash_zero),
        Some(CkbInvoiceStatus::Expired)
    );
}

#[test]
fn test_onchain_fulfilled_mpp_invoice_rejects_unapplied_announce_wait_ack_tlc() {
    use crate::fiber::settle_tlc_set_command::SettleOnChainFulfilledInvoiceCommand;
    use fiber_types::{AppliedFlags, RemoveTlcFulfill, RemoveTlcReason};

    let preimage = gen_rand_sha256_hash();
    let payment_hash: Hash256 = HashAlgorithm::CkbHash.hash(preimage).into();
    let invoice = create_test_invoice(payment_hash, None, true);
    let channel_id = gen_rand_sha256_hash();
    let mut state =
        create_test_channel_state_with_tlc(channel_id, 0, 1000, payment_hash, Some(1000));
    state.tlc_state.received_tlcs.tlcs[0].applied_flags = AppliedFlags::empty();
    state.tlc_state.received_tlcs.tlcs[0].removed_reason =
        Some(RemoveTlcReason::RemoveTlcFulfill(RemoveTlcFulfill {
            payment_preimage: preimage,
        }));

    let store = MockStore::new()
        .with_invoice(invoice, CkbInvoiceStatus::Received)
        .with_channel_state(state)
        .with_onchain_preimage(
            channel_id,
            TLCId::Received(0),
            payment_hash,
            HashAlgorithm::CkbHash,
            preimage,
        );
    assert!(!SettleOnChainFulfilledInvoiceCommand::new(payment_hash, &store).run());
    assert_eq!(
        store.get_invoice_status(&payment_hash),
        Some(CkbInvoiceStatus::Received)
    );
}

#[test]
fn test_inflight_fulfills_prevent_mpp_over_fulfillment() {
    use fiber_types::{RemoveTlcFulfill, RemoveTlcReason};
    use std::collections::HashSet;

    let preimage = gen_rand_sha256_hash();
    let payment_hash: Hash256 = HashAlgorithm::CkbHash.hash(preimage).into();
    let invoice = create_test_invoice(payment_hash, Some(100), true);

    let ch1 = gen_rand_sha256_hash();
    let ch2 = gen_rand_sha256_hash();
    let ch3 = gen_rand_sha256_hash();

    let mut st1 = create_test_channel_state_with_tlc(ch1, 1, 60, payment_hash, Some(100));
    st1.tlc_state.received_tlcs.tlcs[0].removed_reason =
        Some(RemoveTlcReason::RemoveTlcFulfill(RemoveTlcFulfill {
            payment_preimage: preimage,
        }));
    let st2 = create_test_channel_state_with_tlc(ch2, 2, 40, payment_hash, Some(100));
    let st3 = create_test_channel_state_with_tlc(ch3, 3, 60, payment_hash, Some(100));

    // Order ch3 before ch2 in payment_hold_tlcs to reproduce the Hash256 ordering where S3
    // would otherwise be picked ahead of S2 and over-fulfill the 100-unit invoice to 160.
    let store = MockStore::new()
        .with_invoice(invoice, CkbInvoiceStatus::Received)
        .with_preimage(payment_hash, preimage)
        .with_channel_state(st1)
        .with_channel_state(st2)
        .with_channel_state(st3)
        .with_hold_tlc(payment_hash, ch3, 3)
        .with_hold_tlc(payment_hash, ch2, 2);

    let in_flight_fulfills = HashSet::from([(ch2, 2)]);
    let settlements = SettleTlcSetCommand::new_hold_tlc_set_with_options(
        payment_hash,
        &store,
        true,
        SettleTlcOptions {
            in_flight_fulfills,
            ..default_settle_tlc_options()
        },
    )
    .run();

    assert_eq!(settlements.len(), 1);
    assert_eq!(settlements[0].channel_id(), ch3);
    assert_eq!(settlements[0].tlc_id(), 3);
    assert!(matches!(
        settlements[0].remove_tlc_command().reason,
        RemoveTlcReason::RemoveTlcFail(_)
    ));
}

#[test]
fn test_expire_received_invoice_rejects_expiring_inconsistent_mpp_shard() {
    let now = now_timestamp_as_millis_u64();
    let future_expiry = now + 10_000_000;
    let expiring_soon = now + 1_000;

    let payment_hash = gen_rand_sha256_hash();
    let invoice = create_test_invoice(payment_hash, None, true);

    let ch1 = gen_rand_sha256_hash();
    let ch2 = gen_rand_sha256_hash();
    let ch3 = gen_rand_sha256_hash();

    let mut st1 = create_test_channel_state_with_tlc(ch1, 1, 60, payment_hash, Some(100));
    st1.tlc_state.received_tlcs.tlcs[0].expiry = future_expiry;
    let mut st2 = create_test_channel_state_with_tlc(ch2, 2, 40, payment_hash, Some(100));
    st2.tlc_state.received_tlcs.tlcs[0].expiry = future_expiry;
    // S3 declares inconsistent total_amount=200 and is already inside the off-chain expiry window.
    // Because SettleTlcSetCommand loads all non-excluded live holds and rejects inconsistent
    // total_amount, expire_received_invoice_if_unfulfillable must also treat this set as
    // unfulfillable so settle_invoice does not reveal a preimage before SettleReceivedHoldTlcSet
    // rejects all shards.
    let mut st3 = create_test_channel_state_with_tlc(ch3, 3, 10, payment_hash, Some(200));
    st3.tlc_state.received_tlcs.tlcs[0].expiry = expiring_soon;

    let store = MockStore::new()
        .with_invoice(invoice, CkbInvoiceStatus::Received)
        .with_channel_state(st1)
        .with_channel_state(st2)
        .with_channel_state(st3)
        .with_hold_tlc(payment_hash, ch1, 1)
        .with_hold_tlc(payment_hash, ch2, 2)
        .with_hold_tlc(payment_hash, ch3, 3);

    assert!(expire_received_invoice_if_unfulfillable(
        &store,
        payment_hash
    ));
    assert_eq!(
        store.get_invoice_status(&payment_hash),
        Some(CkbInvoiceStatus::Expired)
    );
}

#[test]
fn test_expire_received_invoice_rejects_mismatched_asset_or_hash_hold_tlc() {
    use ckb_types::packed::Script;
    use ckb_types::prelude::*;

    let now = now_timestamp_as_millis_u64();
    let future_expiry = now + 10_000_000;

    // Case 1: MPP invoice with two valid CKB shards + one mismatched-UDT hold row.
    let payment_hash = gen_rand_sha256_hash();
    let invoice = create_test_invoice(payment_hash, Some(1000), true);

    let ch1 = gen_rand_sha256_hash();
    let ch2 = gen_rand_sha256_hash();
    let ch3 = gen_rand_sha256_hash();

    let mut st1 = create_test_channel_state_with_tlc(ch1, 1, 500, payment_hash, Some(1000));
    st1.tlc_state.received_tlcs.tlcs[0].expiry = future_expiry;
    let mut st2 = create_test_channel_state_with_tlc(ch2, 2, 500, payment_hash, Some(1000));
    st2.tlc_state.received_tlcs.tlcs[0].expiry = future_expiry;
    let mut st3 = create_test_channel_state_with_tlc(ch3, 3, 100, payment_hash, Some(1000));
    st3.funding_udt_type_script = Some(Script::new_builder().args([1u8].pack()).build());
    st3.tlc_state.received_tlcs.tlcs[0].expiry = future_expiry;

    let store = MockStore::new()
        .with_invoice(invoice, CkbInvoiceStatus::Received)
        .with_channel_state(st1)
        .with_channel_state(st2)
        .with_channel_state(st3)
        .with_hold_tlc(payment_hash, ch1, 1)
        .with_hold_tlc(payment_hash, ch2, 2)
        .with_hold_tlc(payment_hash, ch3, 3);

    // Negative control: if the mismatched hold row is already excluded via `in_flight_fails`,
    // the remaining valid shards still cover the invoice and must NOT expire it.
    assert!(!expire_received_invoice_if_unfulfillable_with_options(
        &store,
        payment_hash,
        &SettleTlcOptions {
            in_flight_fails: HashSet::from([(ch3, 3)]),
            ..default_settle_tlc_options()
        },
    ));
    assert_eq!(
        store.get_invoice_status(&payment_hash),
        Some(CkbInvoiceStatus::Received)
    );

    // Without exclusion, the mismatched UDT hold row causes `SettleTlcSetCommand` to reject the
    // whole set, so `expire_received_invoice_if_unfulfillable` must expire it before preimage
    // disclosure.
    assert!(expire_received_invoice_if_unfulfillable(
        &store,
        payment_hash
    ));
    assert_eq!(
        store.get_invoice_status(&payment_hash),
        Some(CkbInvoiceStatus::Expired)
    );

    // Case 2: Non-MPP invoice with one valid CkbHash hold row + one Sha256 hold row.
    let payment_hash2 = gen_rand_sha256_hash();
    let invoice2 = create_test_invoice(payment_hash2, Some(1000), false);
    let ch4 = gen_rand_sha256_hash();
    let ch5 = gen_rand_sha256_hash();

    let mut st4 = create_test_channel_state_with_tlc(ch4, 4, 1000, payment_hash2, None);
    st4.tlc_state.received_tlcs.tlcs[0].expiry = future_expiry;
    let mut st5 = create_test_channel_state_with_tlc(ch5, 5, 1000, payment_hash2, None);
    st5.tlc_state.received_tlcs.tlcs[0].expiry = future_expiry;
    st5.tlc_state.received_tlcs.tlcs[0].hash_algorithm = HashAlgorithm::Sha256;

    let store2 = MockStore::new()
        .with_invoice(invoice2, CkbInvoiceStatus::Received)
        .with_channel_state(st4)
        .with_channel_state(st5)
        .with_hold_tlc(payment_hash2, ch4, 4)
        .with_hold_tlc(payment_hash2, ch5, 5);

    assert!(expire_received_invoice_if_unfulfillable(
        &store2,
        payment_hash2
    ));
    assert_eq!(
        store2.get_invoice_status(&payment_hash2),
        Some(CkbInvoiceStatus::Expired)
    );
}
