//! Tests for SettleTlcSetCommand

use crate::fiber::channel::{
    has_pending_tlc_for_payment_hash, ChannelActorState, ChannelActorStateStore,
};
use crate::fiber::onchain_tlc_reconcile::OnChainTlcSettlement;
use crate::fiber::settle_tlc_set_command::{
    SettleOnChainFulfilledInvoiceCommand, SettleTlcSetCommand, TlcSettlement,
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
use std::collections::HashMap;

const TEST_SHARED_SECRET: [u8; 32] = [42u8; 32];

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
        self.channel_states.borrow_mut().insert(channel_id, state);
    }

    fn move_channel_actor_state(&self, old_id: &Hash256, state: ChannelActorState) {
        self.channel_states.borrow_mut().remove(old_id);
        let channel_id = state.id;
        self.channel_states.borrow_mut().insert(channel_id, state);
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
        self.hold_tlcs
            .borrow_mut()
            .entry(payment_hash)
            .or_default()
            .push(hold_tlc);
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

#[test]
fn test_immediate_received_invoice_crash_recovery_and_no_double_settlement() {
    let preimage = Hash256::from([0x77; 32]);
    let payment_hash = Hash256::from(HashAlgorithm::CkbHash.hash(preimage));
    let ch1 = Hash256::from([0x11; 32]);
    let ch2 = Hash256::from([0x22; 32]);
    let ch1_state = create_test_channel_state_with_tlc(ch1, 0, 1000, payment_hash, None);
    let ch2_state = create_test_channel_state_with_tlc(ch2, 0, 1000, payment_hash, None);

    // 1. Initial immediate single-path settlement on an `Open` invoice persists `(ch1, 0)` in
    // `payment_hold_tlcs` before transitioning the invoice to `Received`.
    let store = MockStore::new()
        .with_invoice(
            create_test_invoice(payment_hash, Some(1000), false),
            CkbInvoiceStatus::Open,
        )
        .with_preimage(payment_hash, preimage)
        .with_channel_state(ch1_state.clone())
        .with_channel_state(ch2_state.clone());
    let first =
        SettleTlcSetCommand::new_immediate_tlc_set(payment_hash, vec![(ch1, 0)], &store).run();
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].channel_id(), ch1);
    assert!(is_fulfill_settlement(&first[0]));
    assert_eq!(
        store.get_invoice_status(&payment_hash),
        Some(CkbInvoiceStatus::Received)
    );
    let persisted_holds = store.get_payment_hold_tlcs(payment_hash);
    assert_eq!(persisted_holds.len(), 1);
    assert_eq!(persisted_holds[0].channel_id, ch1);
    assert_eq!(persisted_holds[0].tlc_id, 0);

    // 2. Crash before `ch1` persists `RemoveTlc(Fulfill)`: recovery through
    // `new_received_hold_tlc_set` settles ONLY the persisted `(ch1, 0)` selection.
    let recovered = SettleTlcSetCommand::new_received_hold_tlc_set(payment_hash, &store).run();
    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0].channel_id(), ch1);
    assert!(is_fulfill_settlement(&recovered[0]));

    // 3. Even while `ch1` has NOT yet persisted `RemoveTlc(Fulfill)`, a competing full-value TLC
    // on `ch2` arriving via `SettleTlcSet` MUST be rejected with `HoldTlcTimeout`.
    let competing =
        SettleTlcSetCommand::new_immediate_tlc_set(payment_hash, vec![(ch2, 0)], &store).run();
    assert_eq!(competing.len(), 1);
    assert_eq!(competing[0].channel_id(), ch2);
    assert_eq!(
        get_error_code(&competing[0]),
        Some(TlcErrorCode::HoldTlcTimeout)
    );

    // 4. Even AFTER `ch1` finishes removing its fulfilled TLC and clears `payment_hold_tlcs`
    // while the invoice is still `Received` (before `Paid` is written), a competing full-value
    // TLC on `ch2` MUST still be rejected rather than double-settling the invoice!
    let mut ch1_settled = ch1_state;
    ch1_settled.tlc_state.apply_remove_tlc(TLCId::Received(0));
    store.insert_channel_actor_state(ch1_settled);
    store.remove_payment_hold_tlc(&payment_hash, &ch1, 0);
    assert!(store.get_payment_hold_tlcs(payment_hash).is_empty());

    let late_competing =
        SettleTlcSetCommand::new_immediate_tlc_set(payment_hash, vec![(ch2, 0)], &store).run();
    assert_eq!(late_competing.len(), 1);
    assert_eq!(late_competing[0].channel_id(), ch2);
    assert_eq!(
        get_error_code(&late_competing[0]),
        Some(TlcErrorCode::HoldTlcTimeout)
    );
    assert!(
        SettleTlcSetCommand::new_received_hold_tlc_set(payment_hash, &store)
            .run()
            .is_empty(),
        "once the selected TLC is removed, hold recovery must not pick a competing channel"
    );

    // 5. Crash between persisting `(ch1, 0)` in `payment_hold_tlcs` and marking the invoice
    // `Received` (invoice still `Open`): competing `(ch2, 0)` is rejected while `(ch1, 0)` can
    // still finish the transition.
    let store_mid_crash = MockStore::new()
        .with_invoice(
            create_test_invoice(payment_hash, Some(1000), false),
            CkbInvoiceStatus::Open,
        )
        .with_preimage(payment_hash, preimage)
        .with_hold_tlc(payment_hash, ch1, 0)
        .with_channel_state(create_test_channel_state_with_tlc(
            ch1,
            0,
            1000,
            payment_hash,
            None,
        ))
        .with_channel_state(ch2_state);
    let mid_crash_competing =
        SettleTlcSetCommand::new_immediate_tlc_set(payment_hash, vec![(ch2, 0)], &store_mid_crash)
            .run();
    assert_eq!(mid_crash_competing.len(), 1);
    assert_eq!(mid_crash_competing[0].channel_id(), ch2);
    assert_eq!(
        get_error_code(&mid_crash_competing[0]),
        Some(TlcErrorCode::HoldTlcTimeout)
    );
    assert_eq!(
        store_mid_crash.get_invoice_status(&payment_hash),
        Some(CkbInvoiceStatus::Open)
    );
    let mid_crash_selected =
        SettleTlcSetCommand::new_immediate_tlc_set(payment_hash, vec![(ch1, 0)], &store_mid_crash)
            .run();
    assert_eq!(mid_crash_selected.len(), 1);
    assert_eq!(mid_crash_selected[0].channel_id(), ch1);
    assert!(is_fulfill_settlement(&mid_crash_selected[0]));
    assert_eq!(
        store_mid_crash.get_invoice_status(&payment_hash),
        Some(CkbInvoiceStatus::Received)
    );
}

#[test]
fn test_expire_received_invoice_after_hold_tlc_removed() {
    use crate::fiber::settle_tlc_set_command::expire_received_invoice_if_unfulfillable;

    // 1. Single-path manual hold invoice (no preimage) with removed hold TLC expires.
    let payment_hash = gen_rand_sha256_hash();
    let invoice = create_test_invoice(payment_hash, Some(1000), false);
    let ch1 = gen_rand_sha256_hash();
    let store = MockStore::new()
        .with_invoice(invoice, CkbInvoiceStatus::Received)
        .with_channel_state(create_test_channel_state_with_tlc(
            ch1,
            0,
            1000,
            payment_hash,
            None,
        ));
    // Hold row was already deleted (e.g. after ExpiryTooSoon or on-chain timeout).
    assert!(expire_received_invoice_if_unfulfillable(
        &store,
        payment_hash
    ));
    assert_eq!(
        store.get_invoice_status(&payment_hash),
        Some(CkbInvoiceStatus::Expired)
    );

    // 2a. MPP manual hold invoice whose surviving shard (600) is below the invoice amount (1000)
    // is unfulfillable and MUST expire so `settle_invoice` cannot reveal the preimage without
    // being able to settle the invoice.
    let mpp_hash = gen_rand_sha256_hash();
    let mpp_invoice = create_test_invoice(mpp_hash, Some(1000), true);
    let ch2 = gen_rand_sha256_hash();
    let mpp_store = MockStore::new()
        .with_invoice(mpp_invoice.clone(), CkbInvoiceStatus::Received)
        .with_hold_tlc(mpp_hash, ch2, 0)
        .with_channel_state(create_test_channel_state_with_tlc(
            ch2,
            0,
            600,
            mpp_hash,
            Some(1000),
        ));
    assert!(expire_received_invoice_if_unfulfillable(
        &mpp_store, mpp_hash
    ));
    assert_eq!(
        mpp_store.get_invoice_status(&mpp_hash),
        Some(CkbInvoiceStatus::Expired)
    );

    // 2b. MPP manual hold invoice whose live shards still sum to >= invoice amount stays Received.
    let ch3 = gen_rand_sha256_hash();
    let mpp_full_store = MockStore::new()
        .with_invoice(mpp_invoice, CkbInvoiceStatus::Received)
        .with_hold_tlc(mpp_hash, ch2, 0)
        .with_hold_tlc(mpp_hash, ch3, 0)
        .with_channel_state(create_test_channel_state_with_tlc(
            ch2,
            0,
            600,
            mpp_hash,
            Some(1000),
        ))
        .with_channel_state(create_test_channel_state_with_tlc(
            ch3,
            0,
            400,
            mpp_hash,
            Some(1000),
        ));
    assert!(!expire_received_invoice_if_unfulfillable(
        &mpp_full_store,
        mpp_hash
    ));
    assert_eq!(
        mpp_full_store.get_invoice_status(&mpp_hash),
        Some(CkbInvoiceStatus::Received)
    );

    // 3. Invoice with already-revealed preimage is NEVER expired by this helper.
    let preimage = gen_rand_sha256_hash();
    let revealed_hash = Hash256::from(ckb_hash::blake2b_256(preimage));
    let revealed_invoice = create_test_invoice(revealed_hash, Some(1000), false);
    let revealed_store = MockStore::new()
        .with_invoice(revealed_invoice, CkbInvoiceStatus::Received)
        .with_preimage(revealed_hash, preimage);
    assert!(!expire_received_invoice_if_unfulfillable(
        &revealed_store,
        revealed_hash
    ));
    assert_eq!(
        revealed_store.get_invoice_status(&revealed_hash),
        Some(CkbInvoiceStatus::Received)
    );

    // 4. Manual hold invoice with a live claimable hold TLC meeting the amount stays Received.
    let live_hash = gen_rand_sha256_hash();
    let live_invoice = create_test_invoice(live_hash, Some(1000), false);
    let ch3 = gen_rand_sha256_hash();
    let live_store = MockStore::new()
        .with_invoice(live_invoice, CkbInvoiceStatus::Received)
        .with_hold_tlc(live_hash, ch3, 0)
        .with_channel_state(create_test_channel_state_with_tlc(
            ch3, 0, 1000, live_hash, None,
        ));
    assert!(!expire_received_invoice_if_unfulfillable(
        &live_store,
        live_hash
    ));
    assert_eq!(
        live_store.get_invoice_status(&live_hash),
        Some(CkbInvoiceStatus::Received)
    );
}

#[test]
fn test_ch01_rejects_unapplied_wrong_asset_and_wrong_hash_algorithm_tlcs() {
    use crate::fiber::settle_tlc_set_command::expire_received_invoice_if_unfulfillable;
    use ckb_types::core::ScriptHashType;
    use ckb_types::packed::Script;
    use ckb_types::prelude::{Builder, Entity, Pack};
    use fiber_types::CloseFlags;

    let udt_script = Script::new_builder()
        .code_hash([0x42; 32].pack())
        .hash_type(ScriptHashType::Type)
        .args([1u8, 2, 3, 4].pack())
        .build();

    // 1. Unapplied TLC (`AppliedFlags::empty()`) is ignored by SettleTlcSetCommand and
    //    cannot fulfill an invoice.
    let preimage = gen_rand_sha256_hash();
    let payment_hash = Hash256::from(ckb_hash::blake2b_256(preimage));
    let invoice = create_test_invoice(payment_hash, Some(1000), false);
    let ch_unapplied = gen_rand_sha256_hash();
    let mut st_unapplied =
        create_test_channel_state_with_tlc(ch_unapplied, 0, 1000, payment_hash, None);
    st_unapplied.core.tlc_state.received_tlcs.tlcs[0].applied_flags = AppliedFlags::empty();
    let store = MockStore::new()
        .with_invoice(invoice, CkbInvoiceStatus::Open)
        .with_preimage(payment_hash, preimage)
        .with_channel_state(st_unapplied);
    let settlements = SettleTlcSetCommand::new(payment_hash, vec![(ch_unapplied, 0)], &store).run();
    assert!(settlements.is_empty());
    assert_eq!(
        store.get_invoice_status(&payment_hash),
        Some(CkbInvoiceStatus::Open)
    );

    // 2. Wrong-asset CKB TLC on a force-closed channel must NOT count toward a UDT MPP invoice.
    let udt_preimage = gen_rand_sha256_hash();
    let udt_hash = Hash256::from(ckb_hash::blake2b_256(udt_preimage));
    let udt_invoice = InvoiceBuilder::new(Currency::Fibt)
        .amount(Some(1000))
        .payment_hash(udt_hash)
        .payment_secret(gen_rand_sha256_hash())
        .allow_mpp(true)
        .udt_type_script(udt_script.clone())
        .build()
        .unwrap();
    let ch_ckb_closed = gen_rand_sha256_hash();
    let mut st_ckb_closed =
        create_test_channel_state_with_tlc(ch_ckb_closed, 0, 999, udt_hash, Some(1000));
    st_ckb_closed.core.state = ChannelState::Closed(
        CloseFlags::UNCOOPERATIVE_REMOTE | CloseFlags::WAITING_ONCHAIN_SETTLEMENT,
    );
    st_ckb_closed.core.funding_udt_type_script = None;

    let ch_udt = gen_rand_sha256_hash();
    let mut st_udt = create_test_channel_state_with_tlc(ch_udt, 0, 1, udt_hash, Some(1000));
    st_udt.core.funding_udt_type_script = Some(udt_script.clone());

    let udt_store = MockStore::new()
        .with_invoice(udt_invoice.clone(), CkbInvoiceStatus::Open)
        .with_preimage(udt_hash, udt_preimage)
        .with_hold_tlc(udt_hash, ch_udt, 0)
        .with_channel_state(st_ckb_closed)
        .with_channel_state(st_udt);
    let settlements = SettleTlcSetCommand::new_hold_tlc_set(udt_hash, &udt_store).run();
    assert!(settlements.is_empty());
    assert_eq!(
        udt_store.get_invoice_status(&udt_hash),
        Some(CkbInvoiceStatus::Open)
    );

    // 3. Direct wrong-asset or wrong-hash-algorithm TLC in SettleTlcSetCommand::verify is rejected.
    let ch_wrong_alg = gen_rand_sha256_hash();
    let mut st_wrong_alg =
        create_test_channel_state_with_tlc(ch_wrong_alg, 0, 1000, udt_hash, Some(1000));
    st_wrong_alg.core.funding_udt_type_script = Some(udt_script);
    st_wrong_alg.core.tlc_state.received_tlcs.tlcs[0].hash_algorithm = HashAlgorithm::Sha256;
    let alg_store = MockStore::new()
        .with_invoice(udt_invoice, CkbInvoiceStatus::Received)
        .with_hold_tlc(udt_hash, ch_wrong_alg, 0)
        .with_channel_state(st_wrong_alg);
    // expire_received_invoice_if_unfulfillable must not treat mismatched hash_algorithm as claimable.
    assert!(expire_received_invoice_if_unfulfillable(
        &alg_store, udt_hash
    ));
    assert_eq!(
        alg_store.get_invoice_status(&udt_hash),
        Some(CkbInvoiceStatus::Expired)
    );
}

#[test]
fn test_diff01_expire_received_invoice_checks_expiry_window_and_quarantine() {
    use crate::fiber::settle_tlc_set_command::expire_received_invoice_if_unfulfillable;
    use ckb_types::core::EpochNumberWithFraction;
    use fiber_types::ShuttingDownFlags;

    // 1. ShuttingDown(AWAITING_PENDING_TLCS) with expired hold TLC must expire the Received invoice.
    let hash_expired = gen_rand_sha256_hash();
    let inv_expired = create_test_invoice(hash_expired, Some(1000), false);
    let ch_shutting_down = gen_rand_sha256_hash();
    let mut st_sd =
        create_test_channel_state_with_tlc(ch_shutting_down, 0, 1000, hash_expired, None);
    st_sd.core.state = ChannelState::ShuttingDown(ShuttingDownFlags::AWAITING_PENDING_TLCS);
    st_sd.core.tlc_state.received_tlcs.tlcs[0].expiry =
        now_timestamp_as_millis_u64().saturating_sub(1);
    let store_sd = MockStore::new()
        .with_invoice(inv_expired, CkbInvoiceStatus::Received)
        .with_hold_tlc(hash_expired, ch_shutting_down, 0)
        .with_channel_state(st_sd);
    assert!(expire_received_invoice_if_unfulfillable(
        &store_sd,
        hash_expired
    ));
    assert_eq!(
        store_sd.get_invoice_status(&hash_expired),
        Some(CkbInvoiceStatus::Expired)
    );

    // 2. Non-closed channel whose TLC is within `tlc_expiry_delay` safety window must expire.
    let hash_window = gen_rand_sha256_hash();
    let inv_window = create_test_invoice(hash_window, Some(1000), false);
    let ch_window = gen_rand_sha256_hash();
    let mut st_win = create_test_channel_state_with_tlc(ch_window, 0, 1000, hash_window, None);
    let delay_epoch = EpochNumberWithFraction::new(1, 0, 1);
    st_win.core.commitment_delay_epoch = delay_epoch.full_value();
    let safety_window = crate::fiber::channel::tlc_expiry_delay(&delay_epoch);
    assert!(safety_window > 0);
    st_win.core.tlc_state.received_tlcs.tlcs[0].expiry =
        now_timestamp_as_millis_u64() + safety_window.saturating_sub(1);
    let store_win = MockStore::new()
        .with_invoice(inv_window, CkbInvoiceStatus::Received)
        .with_hold_tlc(hash_window, ch_window, 0)
        .with_channel_state(st_win);
    assert!(expire_received_invoice_if_unfulfillable(
        &store_win,
        hash_window
    ));
    assert_eq!(
        store_win.get_invoice_status(&hash_window),
        Some(CkbInvoiceStatus::Expired)
    );

    // 3. Quarantined (`ChannelState::Stale`) channel must not keep a Received hold invoice alive.
    let hash_stale = gen_rand_sha256_hash();
    let inv_stale = create_test_invoice(hash_stale, Some(1000), false);
    let ch_stale = gen_rand_sha256_hash();
    let mut st_stale = create_test_channel_state_with_tlc(ch_stale, 0, 1000, hash_stale, None);
    st_stale.core.state = ChannelState::Stale;
    let store_stale = MockStore::new()
        .with_invoice(inv_stale, CkbInvoiceStatus::Received)
        .with_hold_tlc(hash_stale, ch_stale, 0)
        .with_channel_state(st_stale);
    assert!(expire_received_invoice_if_unfulfillable(
        &store_stale,
        hash_stale
    ));
    assert_eq!(
        store_stale.get_invoice_status(&hash_stale),
        Some(CkbInvoiceStatus::Expired)
    );
}

#[test]
fn test_amountless_mpp_manual_invoice_onchain_uses_declared_total() {
    use fiber_types::CloseFlags;

    let payment_hash = gen_rand_sha256_hash();
    let invoice = create_test_invoice(payment_hash, None, true);

    let ch1 = gen_rand_sha256_hash();
    let mut st_ch1 = create_test_channel_state_with_tlc(ch1, 0, 500, payment_hash, Some(1000));
    st_ch1.core.state = ChannelState::Closed(
        CloseFlags::UNCOOPERATIVE_REMOTE | CloseFlags::WAITING_ONCHAIN_SETTLEMENT,
    );

    // 1. Partial on-chain TLC (500 of declared 1000) must keep the amountless MPP invoice Open.
    let store_partial = MockStore::new()
        .with_invoice(invoice.clone(), CkbInvoiceStatus::Open)
        .with_channel_state(st_ch1.clone());
    let settlements = SettleTlcSetCommand::new_hold_tlc_set(payment_hash, &store_partial).run();
    assert!(settlements.is_empty());
    assert_eq!(
        store_partial.get_invoice_status(&payment_hash),
        Some(CkbInvoiceStatus::Open)
    );

    // 2. Second on-chain TLC reaches 1000 but declares an inconsistent total_amount (900 != 1000),
    //    so the invoice must still remain Open.
    let ch2 = gen_rand_sha256_hash();
    let mut st_ch2_inconsistent =
        create_test_channel_state_with_tlc(ch2, 0, 500, payment_hash, Some(900));
    st_ch2_inconsistent.core.state = ChannelState::Closed(
        CloseFlags::UNCOOPERATIVE_REMOTE | CloseFlags::WAITING_ONCHAIN_SETTLEMENT,
    );
    let store_inconsistent = MockStore::new()
        .with_invoice(invoice.clone(), CkbInvoiceStatus::Open)
        .with_channel_state(st_ch1.clone())
        .with_channel_state(st_ch2_inconsistent);
    let settlements =
        SettleTlcSetCommand::new_hold_tlc_set(payment_hash, &store_inconsistent).run();
    assert!(settlements.is_empty());
    assert_eq!(
        store_inconsistent.get_invoice_status(&payment_hash),
        Some(CkbInvoiceStatus::Open)
    );

    // 3. Second on-chain TLC with consistent total_amount (Some(1000)) completes the declared
    //    total (500 + 500 == 1000) and transitions the manual invoice Open -> Received.
    let mut st_ch2_consistent =
        create_test_channel_state_with_tlc(ch2, 0, 500, payment_hash, Some(1000));
    st_ch2_consistent.core.state = ChannelState::Closed(
        CloseFlags::UNCOOPERATIVE_REMOTE | CloseFlags::WAITING_ONCHAIN_SETTLEMENT,
    );
    let store_complete = MockStore::new()
        .with_invoice(invoice, CkbInvoiceStatus::Open)
        .with_channel_state(st_ch1)
        .with_channel_state(st_ch2_consistent);
    let settlements = SettleTlcSetCommand::new_hold_tlc_set(payment_hash, &store_complete).run();
    assert!(settlements.is_empty());
    assert_eq!(
        store_complete.get_invoice_status(&payment_hash),
        Some(CkbInvoiceStatus::Received)
    );
}

#[test]
fn test_issue3_expire_received_invoice_does_not_overwrite_concurrent_cancel() {
    use crate::fiber::settle_tlc_set_command::expire_received_invoice_if_unfulfillable;
    use crate::store::{open_store_with_migration, Store};
    use crate::tests::test_utils::TempDir;

    struct CancelDuringHoldScanStore {
        inner: Store,
        target_hash: Hash256,
        triggered: Cell<bool>,
    }

    impl InvoiceStore for CancelDuringHoldScanStore {
        fn get_invoice(&self, id: &Hash256) -> Option<CkbInvoice> {
            self.inner.get_invoice(id)
        }

        fn insert_invoice(
            &self,
            invoice: CkbInvoice,
            preimage: Option<Hash256>,
        ) -> Result<(), InvoiceError> {
            self.inner.insert_invoice(invoice, preimage)
        }

        fn update_invoice_status(
            &self,
            id: &Hash256,
            status: CkbInvoiceStatus,
        ) -> Result<(), InvoiceError> {
            self.inner.update_invoice_status(id, status)
        }

        fn get_invoice_status(&self, id: &Hash256) -> Option<CkbInvoiceStatus> {
            self.inner.get_invoice_status(id)
        }

        fn has_invoice_preimage(&self, id: &Hash256) -> bool {
            self.inner.has_invoice_preimage(id)
        }

        fn expire_received_invoice_if_unsettled(&self, id: &Hash256) -> Result<bool, InvoiceError> {
            self.inner.expire_received_invoice_if_unsettled(id)
        }

        fn list_received_invoice_hashes(&self) -> Vec<Hash256> {
            self.inner.list_received_invoice_hashes()
        }
    }

    impl PreimageStore for CancelDuringHoldScanStore {
        fn insert_preimage(&self, payment_hash: Hash256, preimage: Hash256) {
            self.inner.insert_preimage(payment_hash, preimage);
        }

        fn remove_preimage(&self, payment_hash: &Hash256) {
            self.inner.remove_preimage(payment_hash);
        }

        fn get_preimage(&self, payment_hash: &Hash256) -> Option<Hash256> {
            self.inner.get_preimage(payment_hash)
        }
    }

    impl ChannelActorStateStore for CancelDuringHoldScanStore {
        fn get_ordinary_trampoline_context(
            &self,
            payment_hash: Hash256,
        ) -> Option<fiber_types::TrampolineContext> {
            self.inner.get_ordinary_trampoline_context(payment_hash)
        }

        fn trampoline_payment_session_for_tlc(
            &self,
            payment_hash: Hash256,
            channel_id: Hash256,
            tlc_id: u64,
        ) -> Option<crate::fiber_types::PaymentSessionKey> {
            self.inner
                .trampoline_payment_session_for_tlc(payment_hash, channel_id, tlc_id)
        }

        fn get_channel_actor_state(&self, id: &Hash256) -> Option<ChannelActorState> {
            self.inner.get_channel_actor_state(id)
        }

        fn insert_channel_actor_state(&self, state: ChannelActorState) {
            self.inner.insert_channel_actor_state(state);
        }

        fn move_channel_actor_state(&self, old_id: &Hash256, state: ChannelActorState) {
            self.inner.move_channel_actor_state(old_id, state);
        }

        fn delete_channel_actor_state(&self, id: &Hash256) {
            self.inner.delete_channel_actor_state(id);
        }

        fn get_channel_ids_by_pubkey(&self, pubkey: &Pubkey) -> Vec<Hash256> {
            self.inner.get_channel_ids_by_pubkey(pubkey)
        }

        fn get_channel_states(
            &self,
            pubkey: Option<Pubkey>,
        ) -> Vec<(Pubkey, Hash256, ChannelState)> {
            self.inner.get_channel_states(pubkey)
        }

        fn get_channel_state_by_outpoint(&self, id: &OutPoint) -> Option<ChannelActorState> {
            self.inner.get_channel_state_by_outpoint(id)
        }

        fn get_all_channel_states(&self) -> Vec<ChannelActorState> {
            self.inner.get_all_channel_states()
        }

        fn get_channel_ids_by_payment_hash(&self, payment_hash: &Hash256) -> Vec<Hash256> {
            self.inner.get_channel_ids_by_payment_hash(payment_hash)
        }

        fn insert_payment_custom_records(
            &self,
            payment_hash: &Hash256,
            custom_records: PaymentCustomRecords,
        ) {
            self.inner
                .insert_payment_custom_records(payment_hash, custom_records);
        }

        fn get_payment_custom_records(
            &self,
            payment_hash: &Hash256,
        ) -> Option<PaymentCustomRecords> {
            self.inner.get_payment_custom_records(payment_hash)
        }

        fn insert_payment_hold_tlc(&self, payment_hash: Hash256, hold_tlc: HoldTlc) {
            self.inner.insert_payment_hold_tlc(payment_hash, hold_tlc);
        }

        fn get_payment_hold_tlcs(&self, payment_hash: Hash256) -> Vec<HoldTlc> {
            if payment_hash == self.target_hash && !self.triggered.replace(true) {
                self.inner
                    .update_invoice_status(&payment_hash, CkbInvoiceStatus::Cancelled)
                    .expect("concurrent cancel should succeed");
            }
            self.inner.get_payment_hold_tlcs(payment_hash)
        }

        fn get_node_hold_tlcs(&self) -> HashMap<Hash256, Vec<HoldTlc>> {
            self.inner.get_node_hold_tlcs()
        }

        fn remove_payment_hold_tlc(
            &self,
            payment_hash: &Hash256,
            channel_id: &Hash256,
            tlc_id: u64,
        ) {
            self.inner
                .remove_payment_hold_tlc(payment_hash, channel_id, tlc_id);
        }

        fn get_onchain_tlc_settlement(
            &self,
            channel_id: &Hash256,
            tlc_id: TLCId,
            payment_hash: &Hash256,
        ) -> Option<OnChainTlcSettlement> {
            self.inner
                .get_onchain_tlc_settlement(channel_id, tlc_id, payment_hash)
        }

        fn store_shutdown_settlement_record(
            &self,
            channel_id: &Hash256,
            record: &ShutdownSettlementRecord,
        ) {
            self.inner
                .store_shutdown_settlement_record(channel_id, record);
        }

        fn get_shutdown_settlement_record(
            &self,
            channel_id: &Hash256,
        ) -> Option<ShutdownSettlementRecord> {
            self.inner.get_shutdown_settlement_record(channel_id)
        }

        fn delete_shutdown_settlement_record(&self, channel_id: &Hash256) {
            self.inner.delete_shutdown_settlement_record(channel_id);
        }

        fn get_local_watch_channel(
            &self,
            channel_id: &Hash256,
        ) -> Option<fiber_types::ChannelData> {
            self.inner.get_local_watch_channel(channel_id)
        }
    }

    let dir = TempDir::new("issue3-cancel-race");
    let store =
        open_store_with_migration(dir.as_ref(), false, 0, Box::new(|_| true), Box::new(|_| {}))
            .expect("open store");

    let payment_hash = gen_rand_sha256_hash();
    let invoice = create_test_invoice(payment_hash, Some(1000), false);
    store.insert_invoice(invoice, None).expect("insert invoice");
    store
        .update_invoice_status(&payment_hash, CkbInvoiceStatus::Received)
        .expect("mark invoice received");

    let wrapper = CancelDuringHoldScanStore {
        inner: store,
        target_hash: payment_hash,
        triggered: Cell::new(false),
    };

    assert!(!expire_received_invoice_if_unfulfillable(
        &wrapper,
        payment_hash
    ));
    assert!(wrapper.triggered.get());
    assert_eq!(
        wrapper.get_invoice_status(&payment_hash),
        Some(CkbInvoiceStatus::Cancelled)
    );
}

#[test]
fn test_issue4_reopen_store_recovers_expired_received_invoice_after_last_hold_removed() {
    use crate::fiber::settle_tlc_set_command::reconcile_received_invoices_expiry;
    use crate::store::open_store_with_migration;
    use crate::store::sample::StoreSample;
    use crate::tests::test_utils::TempDir;

    let dir = TempDir::new("issue4-split-write-recovery");
    let payment_hash = gen_rand_sha256_hash();
    let channel_id = gen_rand_sha256_hash();
    let tlc_id = 0u64;

    {
        let store =
            open_store_with_migration(dir.as_ref(), false, 0, Box::new(|_| true), Box::new(|_| {}))
                .expect("open store");

        let invoice = create_test_invoice(payment_hash, Some(1000), false);
        store.insert_invoice(invoice, None).expect("insert invoice");
        store
            .update_invoice_status(&payment_hash, CkbInvoiceStatus::Received)
            .expect("mark invoice received");

        let mut channel_state = ChannelActorState::samples(1)
            .into_iter()
            .next()
            .expect("channel sample");
        channel_state.core.id = channel_id;
        channel_state.core.tlc_state = Default::default();
        channel_state.core.session.remove_effects.clear();
        channel_state
            .core
            .tlc_state
            .received_tlcs
            .tlcs
            .push(TlcInfo {
                status: TlcStatus::Inbound(InboundTlcStatus::Committed),
                tlc_id: TLCId::Received(tlc_id),
                amount: 1000,
                payment_hash,
                attempt_id: None,
                expiry: now_timestamp_as_millis_u64() + 3_600_000,
                hash_algorithm: HashAlgorithm::Sha256,
                onion_packet: None,
                shared_secret: TEST_SHARED_SECRET,
                created_at: CommitmentNumbers::default(),
                removed_reason: None,
                removed_confirmed_at: None,
                forwarding_tlc: None,
                total_amount: None,
                payment_secret: None,
                applied_flags: AppliedFlags::empty(),
                upstream_tlc_key: None,
                is_trampoline_hop: false,
            });
        store.insert_channel_actor_state_for_test(channel_state.clone());
        store.insert_payment_hold_tlc(
            payment_hash,
            HoldTlc {
                channel_id,
                tlc_id,
                hold_expire_at: now_timestamp_as_millis_u64() + 60_000,
            },
        );

        // Simulate a crash after marking the TLC failed/removed and deleting its hold row,
        // before the Received invoice could be transitioned to Expired.
        channel_state.core.tlc_state.set_received_tlc_removed(
            tlc_id,
            RemoveTlcReason::RemoveTlcFail(fiber_types::TlcErrPacket::new(
                TlcErr::new(TlcErrorCode::HoldTlcTimeout),
                &TEST_SHARED_SECRET,
            )),
        );
        store.insert_channel_actor_state(channel_state);
        store.remove_payment_hold_tlc(&payment_hash, &channel_id, tlc_id);

        assert!(store.get_node_hold_tlcs().is_empty());
        assert_eq!(
            store.get_invoice_status(&payment_hash),
            Some(CkbInvoiceStatus::Received)
        );
    }

    // Reopen the real Store from disk and run recovery.
    let reopened =
        open_store_with_migration(dir.as_ref(), false, 0, Box::new(|_| true), Box::new(|_| {}))
            .expect("reopen store");

    assert!(reopened.get_node_hold_tlcs().is_empty());
    assert_eq!(
        reopened.get_invoice_status(&payment_hash),
        Some(CkbInvoiceStatus::Received)
    );

    let expired = reconcile_received_invoices_expiry(&reopened);
    assert_eq!(expired, vec![payment_hash]);
    assert_eq!(
        reopened.get_invoice_status(&payment_hash),
        Some(CkbInvoiceStatus::Expired)
    );
}

#[test]
fn test_quarantined_stale_channel_excluded_from_settle_tlc_set_command() {
    let preimage = gen_rand_sha256_hash();
    let payment_hash = HashAlgorithm::CkbHash.hash(preimage.as_ref()).into();

    // 1. Single-path Open manual hold invoice with a TLC on a quarantined (Stale) channel
    // must NOT transition to Received via SettleTlcSetCommand (hold or immediate).
    let invoice = create_test_invoice(payment_hash, Some(1000), false);
    let ch_stale = gen_rand_sha256_hash();
    let mut st_stale = create_test_channel_state_with_tlc(ch_stale, 0, 1000, payment_hash, None);
    st_stale.core.state = ChannelState::Stale;

    let store_single = MockStore::new()
        .with_invoice(invoice, CkbInvoiceStatus::Open)
        .with_hold_tlc(payment_hash, ch_stale, 0)
        .with_channel_state(st_stale);

    let settlements = SettleTlcSetCommand::new_hold_tlc_set(payment_hash, &store_single).run();
    assert!(settlements.is_empty());
    assert_eq!(
        store_single.get_invoice_status(&payment_hash),
        Some(CkbInvoiceStatus::Open),
        "quarantined Stale channel must not mark an Open hold invoice Received"
    );

    let settlements = SettleTlcSetCommand::new_immediate_tlc_set(
        payment_hash,
        vec![(ch_stale, 0)],
        &store_single,
    )
    .run();
    assert!(settlements.is_empty());
    assert_eq!(
        store_single.get_invoice_status(&payment_hash),
        Some(CkbInvoiceStatus::Open),
        "quarantined Stale channel must not mark an Open immediate invoice Received"
    );

    // 2. MPP invoice with one shard on a ChannelReady channel (500) and the completing shard on
    // a quarantined Stale channel (500) must stay Open (not Received), even if the Stale channel
    // has a queued RemoveTlcFulfill that counted_external_received_tlcs would otherwise inspect.
    let mpp_preimage = gen_rand_sha256_hash();
    let mpp_hash = HashAlgorithm::CkbHash.hash(mpp_preimage.as_ref()).into();
    let mpp_invoice = create_test_invoice(mpp_hash, Some(1000), true);
    let ch_ready = gen_rand_sha256_hash();
    let ch_stale_mpp = gen_rand_sha256_hash();
    let st_ready = create_test_channel_state_with_tlc(ch_ready, 1, 500, mpp_hash, Some(1000));
    let mut st_stale_mpp =
        create_test_channel_state_with_tlc(ch_stale_mpp, 2, 500, mpp_hash, Some(1000));
    st_stale_mpp.core.state = ChannelState::Stale;
    st_stale_mpp
        .retryable_tlc_operations
        .push_back(fiber_types::RetryableTlcOperation::RemoveTlc(
            TLCId::Received(2),
            RemoveTlcReason::RemoveTlcFulfill(fiber_types::RemoveTlcFulfill {
                payment_preimage: mpp_preimage,
            }),
        ));

    let store_mpp = MockStore::new()
        .with_invoice(mpp_invoice, CkbInvoiceStatus::Open)
        .with_hold_tlc(mpp_hash, ch_ready, 1)
        .with_hold_tlc(mpp_hash, ch_stale_mpp, 2)
        .with_channel_state(st_ready)
        .with_channel_state(st_stale_mpp);

    let settlements = SettleTlcSetCommand::new_hold_tlc_set(mpp_hash, &store_mpp).run();
    assert!(settlements.is_empty());
    assert_eq!(
        store_mpp.get_invoice_status(&mpp_hash),
        Some(CkbInvoiceStatus::Open),
        "MPP shard on quarantined Stale channel must not complete an Open invoice"
    );

    // Even with a preimage already present and Received status, a fulfilling TLC on a Stale
    // channel must not count as external fulfilled amount in counted_external_received_tlcs.
    store_mpp
        .update_invoice_status(&mpp_hash, CkbInvoiceStatus::Received)
        .unwrap();
    let store_mpp_with_preimage = store_mpp.with_preimage(mpp_hash, mpp_preimage);
    let settlements =
        SettleTlcSetCommand::new_received_hold_tlc_set(mpp_hash, &store_mpp_with_preimage).run();
    assert!(
        settlements.is_empty(),
        "Stale channel fulfilling TLC must not count toward completing MPP settlement"
    );
}

#[test]
fn test_amountless_mpp_rejects_inconsistent_declared_totals_across_open_and_closed_shards() {
    use fiber_types::CloseFlags;

    let preimage = gen_rand_sha256_hash();
    let payment_hash: Hash256 = HashAlgorithm::CkbHash.hash(preimage.as_ref()).into();
    let invoice = create_test_invoice(payment_hash, None, true);

    let ch_closed = gen_rand_sha256_hash();
    let ch_open = gen_rand_sha256_hash();

    // Case 1: Closed shard of 600 declaring total 1200 + open shard of 400 declaring total 1000.
    // Must reject the open shard as inconsistent rather than settling at 1000.
    let mut st_closed =
        create_test_channel_state_with_tlc(ch_closed, 0, 600, payment_hash, Some(1200));
    st_closed.core.state = ChannelState::Closed(
        CloseFlags::UNCOOPERATIVE_REMOTE | CloseFlags::WAITING_ONCHAIN_SETTLEMENT,
    );
    let st_open = create_test_channel_state_with_tlc(ch_open, 1, 400, payment_hash, Some(1000));

    let store = MockStore::new()
        .with_invoice(invoice.clone(), CkbInvoiceStatus::Open)
        .with_preimage(payment_hash, preimage)
        .with_channel_state(st_closed.clone())
        .with_channel_state(st_open.clone())
        .with_hold_tlc(payment_hash, ch_open, 1);

    let settlements = SettleTlcSetCommand::new_hold_tlc_set(payment_hash, &store).run();
    assert_eq!(settlements.len(), 1);
    assert_eq!(settlements[0].channel_id(), ch_open);
    assert_eq!(
        get_error_code(&settlements[0]),
        Some(TlcErrorCode::IncorrectOrUnknownPaymentDetails),
        "open shard declaring 1000 must be rejected when closed shard declares 1200"
    );
    assert_eq!(
        store.get_invoice_status(&payment_hash),
        Some(CkbInvoiceStatus::Open),
        "invoice must stay Open when open and closed shards disagree on declared total"
    );

    // Case 2: Two closed shards with inconsistent declared totals (1200 vs 1000) + open shard
    // declaring 1000 must also reject rather than counting the inconsistent closed set.
    let ch_closed_2 = gen_rand_sha256_hash();
    let mut st_closed_2 =
        create_test_channel_state_with_tlc(ch_closed_2, 2, 200, payment_hash, Some(1000));
    st_closed_2.core.state = ChannelState::Closed(
        CloseFlags::UNCOOPERATIVE_REMOTE | CloseFlags::WAITING_ONCHAIN_SETTLEMENT,
    );
    let store_inconsistent_closed = MockStore::new()
        .with_invoice(invoice.clone(), CkbInvoiceStatus::Open)
        .with_preimage(payment_hash, preimage)
        .with_channel_state(st_closed)
        .with_channel_state(st_closed_2)
        .with_channel_state(st_open.clone())
        .with_hold_tlc(payment_hash, ch_open, 1);

    let settlements =
        SettleTlcSetCommand::new_hold_tlc_set(payment_hash, &store_inconsistent_closed).run();
    assert_eq!(settlements.len(), 1);
    assert_eq!(
        get_error_code(&settlements[0]),
        Some(TlcErrorCode::IncorrectOrUnknownPaymentDetails)
    );
    assert_eq!(
        store_inconsistent_closed.get_invoice_status(&payment_hash),
        Some(CkbInvoiceStatus::Open)
    );

    // Case 3 (positive control): Closed shard of 600 declaring 1000 + open shard of 400
    // declaring 1000 agree on declared total and settle.
    let mut st_closed_consistent =
        create_test_channel_state_with_tlc(ch_closed, 0, 600, payment_hash, Some(1000));
    st_closed_consistent.core.state = ChannelState::Closed(
        CloseFlags::UNCOOPERATIVE_REMOTE | CloseFlags::WAITING_ONCHAIN_SETTLEMENT,
    );
    let store_consistent = MockStore::new()
        .with_invoice(invoice, CkbInvoiceStatus::Open)
        .with_preimage(payment_hash, preimage)
        .with_channel_state(st_closed_consistent)
        .with_channel_state(st_open)
        .with_hold_tlc(payment_hash, ch_open, 1);

    let settlements = SettleTlcSetCommand::new_hold_tlc_set(payment_hash, &store_consistent).run();
    assert_eq!(settlements.len(), 1);
    assert_eq!(settlements[0].channel_id(), ch_open);
    assert!(is_fulfill_settlement(&settlements[0]));
    assert_eq!(
        store_consistent.get_invoice_status(&payment_hash),
        Some(CkbInvoiceStatus::Received)
    );
}

#[test]
fn test_mpp_replays_selected_fulfills_after_sibling_marks_invoice_paid_and_rejects_competing_tlc() {
    let preimage = gen_rand_sha256_hash();
    let payment_hash: Hash256 = HashAlgorithm::CkbHash.hash(preimage.as_ref()).into();
    let invoice = create_test_invoice(payment_hash, Some(1000), true);

    let ch_a = gen_rand_sha256_hash();
    let ch_b = gen_rand_sha256_hash();
    let ch_c = gen_rand_sha256_hash();

    let st_a = create_test_channel_state_with_tlc(ch_a, 0, 500, payment_hash, Some(1000));
    let st_b = create_test_channel_state_with_tlc(ch_b, 1, 500, payment_hash, Some(1000));
    let st_c = create_test_channel_state_with_tlc(ch_c, 2, 500, payment_hash, Some(1000));

    let store = MockStore::new()
        .with_invoice(invoice, CkbInvoiceStatus::Open)
        .with_preimage(payment_hash, preimage)
        .with_channel_state(st_a)
        .with_channel_state(st_b)
        .with_channel_state(st_c)
        .with_hold_tlc(payment_hash, ch_a, 0)
        .with_hold_tlc(payment_hash, ch_b, 1)
        .with_hold_tlc(payment_hash, ch_c, 2);

    // 1. Initial settlement selects ch_a + ch_b, rejects overpaid ch_c, and prunes ch_c from
    //    payment_hold_tlcs before marking the invoice Received.
    let settlements = SettleTlcSetCommand::new_hold_tlc_set(payment_hash, &store).run();
    assert_eq!(settlements.len(), 3);
    assert_eq!(
        store.get_invoice_status(&payment_hash),
        Some(CkbInvoiceStatus::Received)
    );
    let persisted_holds: Vec<(Hash256, u64)> = store
        .get_payment_hold_tlcs(payment_hash)
        .into_iter()
        .map(|h| (h.channel_id, h.tlc_id))
        .collect();
    assert_eq!(
        persisted_holds,
        vec![(ch_a, 0), (ch_b, 1)],
        "payment_hold_tlcs must retain only the selected multipart fulfill set"
    );

    // 2. Simulate ch_a completing its fulfill and marking the invoice Paid (removing ch_a's TLC
    //    and hold row) before ch_b persisted its fulfill, followed by a restart.
    store.remove_payment_hold_tlc(&payment_hash, &ch_a, 0);
    let mut st_a_after = store.get_channel_actor_state(&ch_a).unwrap();
    st_a_after.tlc_state.received_tlcs.tlcs.clear();
    store.insert_channel_actor_state(st_a_after);
    store
        .update_invoice_status(&payment_hash, CkbInvoiceStatus::Paid)
        .unwrap();

    // 3. Restart recovery runs SettleReceivedHoldTlcSet: must replay ch_b's fulfill even though
    //    the invoice is already Paid and ch_b alone is only 500 < 1000.
    let replay = SettleTlcSetCommand::new_received_hold_tlc_set(payment_hash, &store).run();
    assert_eq!(replay.len(), 1);
    assert_eq!(replay[0].channel_id(), ch_b);
    assert_eq!(replay[0].tlc_id(), 1);
    assert!(
        is_fulfill_settlement(&replay[0]),
        "remaining selected MPP shard must be replayed as fulfill even after invoice is Paid"
    );

    // 4. Non-selected competing TLC ch_c must still be rejected with HoldTlcTimeout.
    let competing =
        SettleTlcSetCommand::new_immediate_tlc_set(payment_hash, vec![(ch_c, 2)], &store).run();
    assert_eq!(competing.len(), 1);
    assert_eq!(competing[0].channel_id(), ch_c);
    assert_eq!(
        get_error_code(&competing[0]),
        Some(TlcErrorCode::HoldTlcTimeout),
        "non-selected competing TLC on Paid MPP invoice must be rejected"
    );
}
