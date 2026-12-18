use std::sync::Mutex;

use fiber_types::SettlementKey;

use ckb_types::{core::ScriptHashType, packed::Byte32, prelude::*};
use fiber_types::TLCId;
use secp256k1::SecretKey;

use crate::fiber::onchain_tlc_reconcile::OnChainTlcSettlement;

use super::*;

impl WatchtowerFeeParams {
    pub(crate) fn from_fee_rate(fee_rate: u64) -> Self {
        Self {
            fee_rate,
            min_pool_fee_rate: FALLBACK_MIN_POOL_FEE_RATE,
            min_rbf_rate: FALLBACK_MIN_POOL_FEE_RATE,
            max_fee_rate: fee_rate,
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_settlement_tx<S: WatchtowerStore>(
    events: &crate::signing::SigningEvents,
    commitment_cell: Cell,
    cell_header_epoch: EpochNumberWithFraction,
    current_epoch: EpochNumberWithFraction,
    current_time: u64,
    self_node_id: &NodeId,
    for_remote: bool,
    channel_data: ChannelData,
    settlement_data: &SettlementData,
    settlement_witness: Option<SettlementWitness>,
    tracked_tlcs: &[TrackedSettlementTlc],
    signer: &LocalSigner,
    cell_collector: &mut dyn CellCollector,
    store: &S,
) -> Result<Option<TransactionView>, Box<dyn std::error::Error>> {
    build_settlement_tx_with_fee_rate(
        events,
        commitment_cell,
        cell_header_epoch,
        current_epoch,
        current_time,
        self_node_id,
        for_remote,
        channel_data,
        settlement_data,
        settlement_witness,
        tracked_tlcs,
        signer,
        cell_collector,
        store,
        crate::ckb::config::DEFAULT_WATCHTOWER_FEE_RATE,
    )
}

#[derive(Default)]
struct MemSweeperStore(std::sync::Mutex<Vec<crate::ckb::BumpTarget>>);

impl crate::ckb::SweeperStore for MemSweeperStore {
    fn get_bump_target(&self, parent_tx_hash: &Hash256) -> Option<crate::ckb::BumpTarget> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .find(|t| &t.parent_tx_hash == parent_tx_hash)
            .cloned()
    }
    fn insert_bump_target(&self, target: crate::ckb::BumpTarget) {
        let mut guard = self.0.lock().unwrap();
        if let Some(existing) = guard
            .iter_mut()
            .find(|t| t.parent_tx_hash == target.parent_tx_hash)
        {
            *existing = target;
        } else {
            guard.push(target);
        }
    }
    fn delete_bump_target(&self, parent_tx_hash: &Hash256) {
        self.0
            .lock()
            .unwrap()
            .retain(|t| &t.parent_tx_hash != parent_tx_hash);
    }
    fn get_all_bump_targets(&self) -> Vec<crate::ckb::BumpTarget> {
        self.0.lock().unwrap().clone()
    }
}

#[derive(Default)]
struct TestWatchtowerStore {
    channels: Mutex<Vec<(NodeId, ChannelData)>>,
    settlements: Mutex<Vec<(Hash256, TLCId, OnChainTlcSettlement)>>,
    preimages: Mutex<Vec<(NodeId, Hash256, Hash256)>>,
    registered_features: Mutex<Vec<ChannelFeatures>>,
}

impl TestWatchtowerStore {
    fn settled_tlcs(&self) -> Vec<(Hash256, [u8; 32])> {
        self.settlements
            .lock()
            .expect("lock poisoned")
            .iter()
            .map(|(channel_id, _, settlement)| (*channel_id, settlement.payment_hash.into()))
            .collect()
    }

    fn settlements(&self) -> Vec<(Hash256, TLCId, OnChainTlcSettlement)> {
        self.settlements.lock().expect("lock poisoned").clone()
    }
}

impl WatchtowerStore for TestWatchtowerStore {
    fn get_watch_channels_with_nodes(&self) -> Vec<(NodeId, ChannelData)> {
        self.channels.lock().expect("lock poisoned").clone()
    }

    fn insert_watch_channel(
        &self,
        _node_id: NodeId,
        _channel_id: Hash256,
        _funding_udt_type_script: Option<Script>,
        _keys: WatchChannelKeys,
        _settlement_data: SettlementData,
        channel_features: ChannelFeatures,
    ) -> bool {
        self.registered_features
            .lock()
            .expect("lock poisoned")
            .push(channel_features);
        true
    }

    fn remove_watch_channel(&self, _node_id: NodeId, _channel_id: Hash256) -> bool {
        true
    }

    fn update_revocation(
        &self,
        _node_id: NodeId,
        _channel_id: Hash256,
        _revocation_data: RevocationData,
        _remote_settlement_data: SettlementData,
    ) {
    }

    fn update_pending_remote_settlement(
        &self,
        _node_id: NodeId,
        _channel_id: Hash256,
        _number: u64,
        _pending_remote_settlement_data: SettlementData,
    ) -> Result<(), String> {
        Ok(())
    }

    fn update_local_settlement(
        &self,
        _node_id: NodeId,
        _channel_id: Hash256,
        _local_settlement_data: SettlementData,
    ) {
    }

    fn insert_watch_preimage(&self, node_id: NodeId, payment_hash: Hash256, preimage: Hash256) {
        self.preimages
            .lock()
            .expect("lock poisoned")
            .push((node_id, payment_hash, preimage));
    }

    fn remove_watch_preimage(&self, _node_id: NodeId, _payment_hash: Hash256) {}

    fn get_watch_preimage(&self, node_id: &NodeId, payment_hash: &Hash256) -> Option<Hash256> {
        self.preimages
            .lock()
            .expect("lock poisoned")
            .iter()
            .find_map(|(stored_node_id, stored_payment_hash, preimage)| {
                (stored_node_id == node_id && stored_payment_hash == payment_hash)
                    .then_some(*preimage)
            })
    }

    fn get_watchtower_signer(
        &self,
        _node_id: &NodeId,
        _channel_id: &Hash256,
    ) -> fiber_types::WatchtowerSignerState {
        fiber_types::WatchtowerSignerState::Internal
    }

    fn put_watchtower_signer(
        &self,
        _node_id: &NodeId,
        _channel_id: &Hash256,
        _state: fiber_types::WatchtowerSignerState,
    ) {
    }

    fn update_watchtower_signer<R, E>(
        &self,
        _node_id: &NodeId,
        _channel_id: &Hash256,
        update: impl FnOnce(&mut fiber_types::WatchtowerSignerState) -> Result<R, E>,
    ) -> Result<R, E> {
        update(&mut fiber_types::WatchtowerSignerState::Internal)
    }

    fn insert_onchain_tlc_settlement(
        &self,
        _node_id: &NodeId,
        channel_id: &Hash256,
        tlc_id: TLCId,
        settlement: OnChainTlcSettlement,
    ) {
        self.settlements
            .lock()
            .expect("lock poisoned")
            .push((*channel_id, tlc_id, settlement));
    }

    fn get_onchain_tlc_settlement(
        &self,
        _node_id: &NodeId,
        channel_id: &Hash256,
        tlc_id: TLCId,
        _payment_hash: &Hash256,
    ) -> Option<OnChainTlcSettlement> {
        self.settlements
            .lock()
            .expect("lock poisoned")
            .iter()
            .find_map(|(id, stored_tlc_id, settlement)| {
                (id == channel_id && *stored_tlc_id == tlc_id).then(|| settlement.clone())
            })
    }
}

fn commitment_lock_prefix() -> Script {
    Script::new_builder()
        .code_hash(Byte32::from([1u8; 32]))
        .hash_type(ScriptHashType::Type)
        .args([2u8; 36].to_vec().pack())
        .build()
}

fn settlement_lock(prefix: &Script) -> Script {
    let mut args = prefix.args().raw_data().to_vec();
    args.extend_from_slice(&[3u8; 20]);
    args.push(1);
    args.push(ChannelFeatures::V2.bits());
    prefix.clone().as_builder().args(args.pack()).build()
}

fn settlement_witness(payment_hash: [u8; 32]) -> Vec<u8> {
    settlement_witness_with_unlock(
        payment_hash,
        Unlock {
            unlock_type: 0,
            with_preimage: false,
            signature: [0u8; 65],
            preimage: None,
        },
    )
}

fn test_htlc(payment_hash: [u8; 32]) -> Htlc {
    Htlc {
        htlc_type: 0,
        payment_amount: 1_000,
        payment_hash: payment_hash.to_vec(),
        remote_htlc_pubkey_hash: [4u8; 20],
        local_htlc_pubkey_hash: [5u8; 20],
        htlc_expiry: 0,
    }
}

fn tracked_tlc(payment_hash: [u8; 32], tlc_id: u64) -> TrackedSettlementTlc {
    TrackedSettlementTlc {
        tlc_id: TLCId::Offered(tlc_id),
        payment_hash: payment_hash.into(),
        hash_algorithm: HashAlgorithm::CkbHash,
        witness: test_htlc(payment_hash).to_witness(),
        channel_features: ChannelFeatures::V2,
    }
}

fn watched_outpoints(
    outpoint: OutPoint,
    payment_hashes: &[[u8; 32]],
) -> HashMap<OutPoint, Vec<TrackedSettlementTlc>> {
    HashMap::from([(
        outpoint,
        payment_hashes
            .iter()
            .enumerate()
            .map(|(index, payment_hash)| tracked_tlc(*payment_hash, index as u64))
            .collect(),
    )])
}

#[test]
fn tracked_settlement_tlcs_accepts_private_key_only_channel() {
    let local_settlement_key = Privkey::from(&[1; 32]);
    let remote_settlement_key = Privkey::from(&[2; 32]).pubkey();
    let settlement_data = SettlementData {
        local_amount: 3_000,
        remote_amount: 2_000,
        tlcs: Vec::new(),
    };
    let channel_data = ChannelData {
        channel_id: [9u8; 32].into(),
        funding_udt_type_script: None,
        local_settlement_key: Some(local_settlement_key.clone()),
        local_settlement_key_pubkey: None,
        remote_settlement_key,
        local_funding_pubkey: Privkey::from(&[3; 32]).pubkey(),
        remote_funding_pubkey: Privkey::from(&[4; 32]).pubkey(),
        remote_settlement_data: settlement_data.clone(),
        pending_remote_settlement_data: settlement_data.clone(),
        local_settlement_data: settlement_data.clone(),
        revocation_data: None,
        channel_features: ChannelFeatures::V2,
    };
    let witness = settlement_data_to_witness(
        &settlement_data,
        false,
        local_settlement_key.pubkey(),
        remote_settlement_key,
    );
    let mut lock_args =
        ckb_hash::blake2b_256(channel_data_x_only_aggregated_pubkey(&channel_data, true))[..20]
            .to_vec();
    lock_args.extend_from_slice(&0u64.to_le_bytes());
    lock_args.extend_from_slice(&0u64.to_be_bytes());
    lock_args.extend_from_slice(blake160(&witness).as_ref());
    lock_args.extend_from_slice(&[0, ChannelFeatures::V2.bits()]);
    let commitment_lock = get_script_by_contract(Contract::CommitmentLock, &lock_args);

    assert_eq!(
        crate::tests::verified_tracked_settlement_tlcs(&commitment_lock, &channel_data, false),
        Some(Vec::new())
    );
}

fn settlement_witness_with_unlock(payment_hash: [u8; 32], unlock: Unlock) -> Vec<u8> {
    settlement_witness_with_unlocks(&[payment_hash], vec![unlock])
}

fn settlement_witness_with_unlocks(payment_hashes: &[[u8; 32]], unlocks: Vec<Unlock>) -> Vec<u8> {
    let settlement_witness = SettlementWitness {
        pending_htlc_count: payment_hashes.len(),
        pending_htlcs: payment_hashes
            .iter()
            .enumerate()
            .map(|(index, prefix)| {
                test_htlc(tracked_tlc(*prefix, index as u64).payment_hash.into())
            })
            .collect(),
        settlement_remote_pubkey_hash: [6u8; 20],
        settlement_remote_amount: 2_000,
        settlement_local_pubkey_hash: [7u8; 20],
        settlement_local_amount: 3_000,
        unlocks: vec![],
    };

    let mut witness = [
        XUDT_COMPATIBLE_WITNESS.as_slice(),
        &[unlocks.len() as u8],
        settlement_witness.to_witness().as_slice(),
    ]
    .concat();
    for unlock in unlocks {
        witness.extend_from_slice(&unlock.to_witness());
    }
    witness
}

fn settlement_witness_final_party_unlock(
    payment_hashes: [[u8; 32]; 2],
    unlock_type: u8,
) -> Vec<u8> {
    let settlement_witness = SettlementWitness {
        pending_htlc_count: 2,
        pending_htlcs: payment_hashes
            .into_iter()
            .enumerate()
            .map(|(index, prefix)| test_htlc(tracked_tlc(prefix, index as u64).payment_hash.into()))
            .collect(),
        settlement_remote_pubkey_hash: [6u8; 20],
        settlement_remote_amount: 2_000,
        settlement_local_pubkey_hash: [7u8; 20],
        settlement_local_amount: 3_000,
        unlocks: vec![],
    };
    let unlock = Unlock {
        unlock_type,
        with_preimage: false,
        signature: [0u8; 65],
        preimage: None,
    };

    [
        XUDT_COMPATIBLE_WITNESS.as_slice(),
        &[0x01],
        settlement_witness.to_witness().as_slice(),
        unlock.to_witness().as_slice(),
    ]
    .concat()
}

fn tx_with_input_output_and_witness(
    input_out_point: OutPoint,
    output_lock: Script,
    witness: Option<Vec<u8>>,
) -> Transaction {
    tx_with_inputs_outputs_and_witnesses(
        vec![input_out_point],
        vec![output_lock],
        witness.into_iter().collect(),
    )
}

fn tx_with_inputs_outputs_and_witnesses(
    input_out_points: Vec<OutPoint>,
    output_locks: Vec<Script>,
    witnesses: Vec<Vec<u8>>,
) -> Transaction {
    let mut tx_builder = Transaction::default().as_advanced_builder();
    for input_out_point in input_out_points {
        tx_builder = tx_builder.input(
            CellInput::new_builder()
                .previous_output(input_out_point)
                .build(),
        );
    }
    for output_lock in output_locks {
        tx_builder = tx_builder
            .output(CellOutput::new_builder().lock(output_lock).build())
            .output_data(Bytes::default());
    }
    for witness in witnesses {
        tx_builder = tx_builder.witness(witness.pack());
    }
    tx_builder.build().data()
}

#[test]
fn settlement_builder_rejects_preimage_for_different_full_hash() {
    let self_node_id = NodeId::local();
    let preimage: Hash256 = [11u8; 32].into();
    let stored_payment_hash: Hash256 = HashAlgorithm::CkbHash.hash(preimage).into();
    let mut queried_payment_hash_bytes: [u8; 32] = stored_payment_hash
        .as_ref()
        .try_into()
        .expect("payment hash");
    queried_payment_hash_bytes[31] ^= 1;
    let queried_payment_hash: Hash256 = queried_payment_hash_bytes.into();
    let local_settlement_key = Privkey::from(&[1; 32]);
    let remote_settlement_key = Privkey::from(&[2; 32]).pubkey();
    let settlement_tlc = fiber_types::SettlementTlc {
        tlc_id: TLCId::Offered(0),
        hash_algorithm: HashAlgorithm::CkbHash,
        payment_amount: 1_000,
        payment_hash: queried_payment_hash,
        expiry: 60_000,
        local_key: Some(Privkey::from(&[3; 32])),
        local_key_pubkey: None,
        local_key_commitment_number: None,
        remote_key: Privkey::from(&[4; 32]).pubkey(),
    };
    let tracked_tlcs = vec![TrackedSettlementTlc {
        tlc_id: settlement_tlc.tlc_id.flip(),
        payment_hash: settlement_tlc.payment_hash,
        hash_algorithm: settlement_tlc.hash_algorithm,
        witness: settlement_tlc_to_witness(&settlement_tlc, false),
        channel_features: ChannelFeatures::V2,
    }];
    let settlement_data = SettlementData {
        local_amount: 100_000_000_000,
        remote_amount: 100_000_000_000,
        tlcs: vec![settlement_tlc],
    };
    let channel_data = ChannelData {
        channel_id: [9u8; 32].into(),
        funding_udt_type_script: None,
        local_settlement_key: Some(local_settlement_key.clone()),
        local_settlement_key_pubkey: Some(local_settlement_key.pubkey()),
        remote_settlement_key,
        local_funding_pubkey: Privkey::from(&[5; 32]).pubkey(),
        remote_funding_pubkey: Privkey::from(&[6; 32]).pubkey(),
        remote_settlement_data: settlement_data.clone(),
        pending_remote_settlement_data: settlement_data.clone(),
        local_settlement_data: settlement_data.clone(),
        revocation_data: None,
        channel_features: ChannelFeatures::V2,
    };
    let settlement_witness = SettlementWitness::build_from_witness(
        &[
            &[0u8],
            settlement_data_to_witness(
                &settlement_data,
                false,
                local_settlement_key.pubkey(),
                remote_settlement_key,
            )
            .as_slice(),
        ]
        .concat(),
    )
    .expect("settlement witness");

    let delay_epoch = EpochNumberWithFraction::new(3, 0, 1);
    let since = Since::new(
        SinceType::EpochNumberWithFraction,
        delay_epoch.full_value(),
        true,
    )
    .value();
    let mut lock_args = vec![0u8; 20];
    lock_args.extend_from_slice(&since.to_le_bytes());
    lock_args.extend_from_slice(&0u64.to_be_bytes());
    lock_args.extend_from_slice(
        blake160(&settlement_data_to_witness(
            &settlement_data,
            false,
            local_settlement_key.pubkey(),
            remote_settlement_key,
        ))
        .as_ref(),
    );
    lock_args.extend_from_slice(&[1, ChannelFeatures::V2.bits()]);
    let lock = Script::new_builder()
        .code_hash(Byte32::from([1u8; 32]))
        .hash_type(ScriptHashType::Type)
        .args(lock_args.pack())
        .build();
    let type_script = Script::new_builder()
        .code_hash(Byte32::from([2u8; 32]))
        .hash_type(ScriptHashType::Type)
        .build();
    let commitment_cell = Cell {
        output: CellOutput::new_builder()
            .capacity(200_000_000_000u64)
            .lock(lock)
            .type_(Some(type_script).pack())
            .build()
            .into(),
        // A safe builder returns before inspecting output data because no exact preimage
        // exists for the queried full hash. A prefix-only regression would reach this
        // deliberately invalid sentinel.
        output_data: Some(ckb_jsonrpc_types::JsonBytes::from_vec(Vec::new())),
        out_point: OutPoint::new(Byte32::from([3u8; 32]), 0).into(),
        block_number: 0u64.into(),
        tx_index: 0u32.into(),
    };
    let store = TestWatchtowerStore::default();
    store.insert_watch_preimage(self_node_id.clone(), stored_payment_hash, preimage);
    let signer = LocalSigner::new(SecretKey::from_slice(&[7u8; 32]).expect("secret key"));
    let mut cell_collector = new_default_cell_collector("http://127.0.0.1:8114");

    let result = build_settlement_tx(
        &Default::default(),
        commitment_cell,
        EpochNumberWithFraction::new(10, 0, 1),
        EpochNumberWithFraction::new(10, 0, 1),
        0,
        &self_node_id,
        false,
        channel_data,
        &settlement_data,
        Some(settlement_witness),
        &tracked_tlcs,
        &signer,
        &mut cell_collector,
        &store,
    );

    assert!(
        matches!(result, Ok(None)),
        "a preimage for a different full hash must not start settlement construction: {result:?}"
    );
}

#[test]
fn settlement_witness_rejects_short_payment_hash() {
    let payment_hash: Vec<u8> = (0..32).collect();
    let mut v2_htlc = vec![0u8];
    v2_htlc.extend_from_slice(&1_000u128.to_le_bytes());
    v2_htlc.extend_from_slice(&payment_hash);
    v2_htlc.extend_from_slice(&[4u8; 20]);
    v2_htlc.extend_from_slice(&[5u8; 20]);
    v2_htlc.extend_from_slice(&0u64.to_le_bytes());
    let v2_witness = [
        &[0u8, 1u8],
        v2_htlc.as_slice(),
        &[6u8; 20],
        &2_000u128.to_le_bytes(),
        &[7u8; 20],
        &3_000u128.to_le_bytes(),
        &[1u8, 1u8],
        &[0u8; 65],
        &payment_hash,
    ]
    .concat();
    let parsed = SettlementWitness::build_from_witness(&v2_witness).expect("V2 settlement witness");
    assert_eq!(parsed.pending_htlcs[0].payment_hash, payment_hash);
    assert_eq!(parsed.unlocks[0].witness_len(), 99);

    let mut old_witness = v2_witness;
    old_witness.drain(2 + 17 + 20..2 + 17 + 32);
    assert!(SettlementWitness::build_from_witness(&old_witness).is_none());
}

#[test]
fn first_settlement_witness_uses_v2_layout() {
    let payment_hash_bytes: [u8; 32] = (0..32)
        .map(|value| value as u8)
        .collect::<Vec<_>>()
        .try_into()
        .unwrap();
    let payment_hash: Hash256 = payment_hash_bytes.into();
    let settlement_data = SettlementData {
        local_amount: 2_000,
        remote_amount: 3_000,
        tlcs: vec![fiber_types::SettlementTlc {
            tlc_id: TLCId::Offered(0),
            hash_algorithm: HashAlgorithm::CkbHash,
            payment_amount: 1_000,
            payment_hash,
            expiry: 0,
            local_key: Some(Privkey::from(&[1u8; 32])),
            local_key_pubkey: None,
            local_key_commitment_number: None,
            remote_key: Privkey::from(&[2u8; 32]).pubkey(),
        }],
    };

    let witness = settlement_data_to_witness(
        &settlement_data,
        false,
        Privkey::from(&[3u8; 32]).pubkey(),
        Privkey::from(&[4u8; 32]).pubkey(),
    );
    let parsed = SettlementWitness::build_from_witness(&[&[0u8], witness.as_slice()].concat())
        .expect("V2 first settlement witness");

    assert_eq!(parsed.pending_htlcs[0].payment_hash, payment_hash.as_ref());
}

#[test]
fn feature_bitmap_watch_channel_registration_reaches_store() {
    let store = TestWatchtowerStore::default();
    let settlement_data = SettlementData {
        local_amount: 1,
        remote_amount: 2,
        tlcs: vec![],
    };
    store.insert_watch_channel(
        NodeId::local(),
        [1u8; 32].into(),
        None,
        WatchChannelKeys {
            local_settlement: SettlementKey::local(Privkey::from(&[1u8; 32])),
            remote_settlement: Privkey::from(&[2u8; 32]).pubkey(),
            local_funding: Privkey::from(&[3u8; 32]).pubkey(),
            remote_funding: Privkey::from(&[4u8; 32]).pubkey(),
        },
        settlement_data,
        ChannelFeatures::V2,
    );

    assert_eq!(
        *store.registered_features.lock().expect("lock poisoned"),
        vec![ChannelFeatures::V2]
    );
}

#[test]
fn unrelated_same_prefix_tx_does_not_pollute_store() {
    let lock_prefix = commitment_lock_prefix();
    let channel_id: Hash256 = [9u8; 32].into();
    let payment_hash = [42u8; 32];
    let attacker_tx = tx_with_input_output_and_witness(
        OutPoint::new([8u8; 32].pack(), 0),
        settlement_lock(&lock_prefix),
        Some(settlement_witness(payment_hash)),
    );
    let mut watched_outpoints =
        watched_outpoints(OutPoint::new([7u8; 32].pack(), 0), &[[43u8; 32]]);
    let mut processed_tx_hashes = HashSet::new();
    let store = TestWatchtowerStore::default();
    let self_node_id = NodeId::local();

    let processed = process_watched_settlement_tx(
        &attacker_tx,
        &mut watched_outpoints,
        &mut processed_tx_hashes,
        &lock_prefix,
        &channel_id,
        &store,
        &self_node_id,
    );

    assert!(processed.is_none());
    assert!(store.settled_tlcs().is_empty());
    assert_eq!(watched_outpoints.len(), 1);
}

#[test]
fn watched_non_first_input_does_not_parse_unrelated_witness_zero() {
    let lock_prefix = commitment_lock_prefix();
    let channel_id: Hash256 = [9u8; 32].into();
    let malicious_payment_hash = [42u8; 32];
    let watched_out_point = OutPoint::new([7u8; 32].pack(), 0);
    let fee_out_point = OutPoint::new([8u8; 32].pack(), 0);
    let tx = tx_with_inputs_outputs_and_witnesses(
        vec![fee_out_point, watched_out_point.clone()],
        vec![settlement_lock(&lock_prefix)],
        vec![settlement_witness(malicious_payment_hash), vec![]],
    );
    let mut watched_outpoints = watched_outpoints(watched_out_point, &[malicious_payment_hash]);
    let mut processed_tx_hashes = HashSet::new();
    let store = TestWatchtowerStore::default();
    let self_node_id = NodeId::local();

    let processed = process_watched_settlement_tx(
        &tx,
        &mut watched_outpoints,
        &mut processed_tx_hashes,
        &lock_prefix,
        &channel_id,
        &store,
        &self_node_id,
    );

    assert_eq!(processed, None);
    assert!(store.settled_tlcs().is_empty());
}

#[test]
fn watched_settlement_tx_updates_store_and_tracks_next_outpoint() {
    let lock_prefix = commitment_lock_prefix();
    let channel_id: Hash256 = [9u8; 32].into();
    let payment_hash = [42u8; 32];
    let first_commitment_out_point = OutPoint::new([7u8; 32].pack(), 0);
    let tx = tx_with_input_output_and_witness(
        first_commitment_out_point.clone(),
        settlement_lock(&lock_prefix),
        Some(settlement_witness(payment_hash)),
    );
    let tracked = tracked_tlc(payment_hash, 0);
    let mut watched_outpoints =
        HashMap::from([(first_commitment_out_point, vec![tracked.clone()])]);
    let mut processed_tx_hashes = HashSet::new();
    let store = TestWatchtowerStore::default();
    let self_node_id = NodeId::local();

    let processed = process_watched_settlement_tx(
        &tx,
        &mut watched_outpoints,
        &mut processed_tx_hashes,
        &lock_prefix,
        &channel_id,
        &store,
        &self_node_id,
    );

    assert_eq!(processed, Some(0));
    assert_eq!(store.settled_tlcs(), vec![(channel_id, payment_hash)]);
    assert_eq!(
        store.settlements(),
        vec![(
            channel_id,
            TLCId::Offered(0),
            OnChainTlcSettlement {
                payment_hash: tracked.payment_hash,
                hash_algorithm: HashAlgorithm::CkbHash,
                preimage: None,
                tx_hash: tx.calc_tx_hash().into(),
                tlc_index: 0,
            },
        )]
    );
    assert!(watched_outpoints.contains_key(&OutPoint::new(tx.calc_tx_hash(), 0)));
}

#[test]
fn shared_prefix_unlock_index_maps_to_exact_tlc() {
    let lock_prefix = commitment_lock_prefix();
    let channel_id: Hash256 = [9u8; 32].into();
    let first_hash = [42u8; 32];
    let mut second_hash = first_hash;
    second_hash[31] = 43;
    assert_eq!(&first_hash[..20], &second_hash[..20]);
    let tracked = [tracked_tlc(first_hash, 0), tracked_tlc(second_hash, 1)];
    assert_ne!(tracked[0].payment_hash, tracked[1].payment_hash);

    let first_commitment_out_point = OutPoint::new([7u8; 32].pack(), 0);
    let tx = tx_with_input_output_and_witness(
        first_commitment_out_point.clone(),
        settlement_lock(&lock_prefix),
        Some(settlement_witness_with_unlocks(
            &[first_hash, second_hash],
            vec![Unlock {
                unlock_type: 1,
                with_preimage: false,
                signature: [0u8; 65],
                preimage: None,
            }],
        )),
    );
    let mut watched_outpoints = HashMap::from([(first_commitment_out_point, tracked.to_vec())]);
    let mut processed_tx_hashes = HashSet::new();
    let store = TestWatchtowerStore::default();

    assert_eq!(
        process_watched_settlement_tx(
            &tx,
            &mut watched_outpoints,
            &mut processed_tx_hashes,
            &lock_prefix,
            &channel_id,
            &store,
            &NodeId::local(),
        ),
        Some(0)
    );

    let settlements = store.settlements();
    assert_eq!(settlements.len(), 1);
    assert_eq!(settlements[0].1, TLCId::Offered(1));
    assert_eq!(settlements[0].2.payment_hash, tracked[1].payment_hash);
    let remaining = watched_outpoints
        .get(&OutPoint::new(tx.calc_tx_hash(), 0))
        .expect("next settlement outpoint tracked");
    assert_eq!(remaining, &tracked[..1]);
}

#[test]
fn final_party_unlock_keeps_pending_tlcs_tracked() {
    let lock_prefix = commitment_lock_prefix();
    let channel_id: Hash256 = [9u8; 32].into();
    let payment_hashes = [[41u8; 32], [42u8; 32]];
    let first_commitment_out_point = OutPoint::new([7u8; 32].pack(), 0);
    let tx = tx_with_input_output_and_witness(
        first_commitment_out_point.clone(),
        settlement_lock(&lock_prefix),
        Some(settlement_witness_final_party_unlock(payment_hashes, 0xFE)),
    );
    let tracked = [
        tracked_tlc(payment_hashes[0], 0),
        tracked_tlc(payment_hashes[1], 1),
    ];
    let mut watched_outpoints = HashMap::from([(first_commitment_out_point, tracked.to_vec())]);
    let mut processed_tx_hashes = HashSet::new();
    let store = TestWatchtowerStore::default();
    let self_node_id = NodeId::local();

    let processed = process_watched_settlement_tx(
        &tx,
        &mut watched_outpoints,
        &mut processed_tx_hashes,
        &lock_prefix,
        &channel_id,
        &store,
        &self_node_id,
    );

    assert_eq!(processed, Some(0));
    assert!(
        store.settlements().is_empty(),
        "a party-balance unlock is not a settlement proof for any pending TLC"
    );
    assert_eq!(
        watched_outpoints.get(&OutPoint::new(tx.calc_tx_hash(), 0)),
        Some(&tracked.to_vec()),
        "the successor witness still contains every pending TLC"
    );
}

#[test]
fn terminal_final_party_unlock_records_settled_without_preimage() {
    // Issue #1611: after #1583 the watchtower skips every final-party unlock. When the
    // unlock consumes the last commitment cell (no successor commitment output), the
    // terminal sweep carries every still-pending TLC off-chain. B (the offering party of
    // the expired TLC) may legally sweep it, but without a settlement record the channel
    // reconciliation stays incomplete forever and `RemoveTlc` is never propagated upstream.
    let lock_prefix = commitment_lock_prefix();
    let channel_id: Hash256 = [9u8; 32].into();
    let payment_hashes = [[41u8; 32], [42u8; 32]];
    let first_commitment_out_point = OutPoint::new([7u8; 32].pack(), 0);
    let tracked = [
        tracked_tlc(payment_hashes[0], 0),
        tracked_tlc(payment_hashes[1], 1),
    ];
    // A terminal settlement consumes the last commitment cell: the output is a plain
    // party-balance cell, not a successor commitment cell carrying the pending TLCs.
    let party_balance_lock = Script::new_builder().args([1u8; 8].to_vec().pack()).build();
    for unlock_type in [0xFE, 0xFF] {
        let tx = tx_with_input_output_and_witness(
            first_commitment_out_point.clone(),
            party_balance_lock.clone(),
            Some(settlement_witness_with_unlocks(
                &payment_hashes,
                vec![Unlock {
                    unlock_type,
                    with_preimage: false,
                    signature: [0u8; 65],
                    preimage: None,
                }],
            )),
        );
        let mut watched_outpoints =
            HashMap::from([(first_commitment_out_point.clone(), tracked.to_vec())]);
        let mut processed_tx_hashes = HashSet::new();
        let store = TestWatchtowerStore::default();
        let self_node_id = NodeId::local();

        let processed = process_watched_settlement_tx(
            &tx,
            &mut watched_outpoints,
            &mut processed_tx_hashes,
            &lock_prefix,
            &channel_id,
            &store,
            &self_node_id,
        );

        assert_eq!(processed, Some(0), "unlock 0x{:02x}", unlock_type);
        let settlements = store.settlements();
        assert_eq!(
            settlements.len(),
            2,
            "unlock 0x{:02x}: every terminal-swept TLC needs a settlement record",
            unlock_type
        );
        for (index, tlc) in tracked.iter().enumerate() {
            let (stored_channel_id, stored_tlc_id, settlement) = &settlements[index];
            assert_eq!(stored_channel_id, &channel_id);
            assert_eq!(stored_tlc_id, &tlc.tlc_id);
            assert_eq!(settlement.payment_hash, tlc.payment_hash);
            assert_eq!(settlement.hash_algorithm, tlc.hash_algorithm);
            assert!(
                settlement.preimage.is_none(),
                "unlock 0x{:02x}: terminal sweep settles the TLC without a preimage",
                unlock_type
            );
        }
        assert!(
            watched_outpoints.is_empty(),
            "unlock 0x{:02x}: no successor commitment cell remains after a terminal sweep",
            unlock_type
        );
    }
}

#[test]
fn final_party_unlock_only_removes_explicitly_unlocked_tlc() {
    let lock_prefix = commitment_lock_prefix();
    let channel_id: Hash256 = [9u8; 32].into();
    let payment_hashes = [[41u8; 32], [42u8; 32]];
    let first_commitment_out_point = OutPoint::new([7u8; 32].pack(), 0);
    let tx = tx_with_input_output_and_witness(
        first_commitment_out_point.clone(),
        settlement_lock(&lock_prefix),
        Some(settlement_witness_with_unlocks(
            &payment_hashes,
            vec![
                Unlock {
                    unlock_type: 0xFE,
                    with_preimage: false,
                    signature: [0u8; 65],
                    preimage: None,
                },
                Unlock {
                    unlock_type: 1,
                    with_preimage: false,
                    signature: [0u8; 65],
                    preimage: None,
                },
            ],
        )),
    );
    let tracked = [
        tracked_tlc(payment_hashes[0], 0),
        tracked_tlc(payment_hashes[1], 1),
    ];
    let mut watched_outpoints = HashMap::from([(first_commitment_out_point, tracked.to_vec())]);
    let mut processed_tx_hashes = HashSet::new();
    let store = TestWatchtowerStore::default();

    let processed = process_watched_settlement_tx(
        &tx,
        &mut watched_outpoints,
        &mut processed_tx_hashes,
        &lock_prefix,
        &channel_id,
        &store,
        &NodeId::local(),
    );

    assert_eq!(processed, Some(0));
    let settlements = store.settlements();
    assert_eq!(settlements.len(), 1);
    assert_eq!(settlements[0].1, TLCId::Offered(1));
    assert_eq!(settlements[0].2.payment_hash, tracked[1].payment_hash);
    assert_eq!(
        watched_outpoints.get(&OutPoint::new(tx.calc_tx_hash(), 0)),
        Some(&tracked[..1].to_vec()),
        "only the explicitly index-unlocked TLC leaves the successor witness"
    );
}

#[test]
fn watched_tx_does_not_track_extra_same_prefix_output() {
    let lock_prefix = commitment_lock_prefix();
    let channel_id: Hash256 = [9u8; 32].into();
    let payment_hash = [42u8; 32];
    let first_commitment_out_point = OutPoint::new([7u8; 32].pack(), 0);
    let tx = tx_with_inputs_outputs_and_witnesses(
        vec![first_commitment_out_point.clone()],
        vec![settlement_lock(&lock_prefix), settlement_lock(&lock_prefix)],
        vec![settlement_witness(payment_hash)],
    );
    let extra_same_prefix_out_point = OutPoint::new(tx.calc_tx_hash(), 1);
    let mut watched_outpoints = watched_outpoints(first_commitment_out_point, &[payment_hash]);
    let mut processed_tx_hashes = HashSet::new();
    let store = TestWatchtowerStore::default();
    let self_node_id = NodeId::local();

    let processed = process_watched_settlement_tx(
        &tx,
        &mut watched_outpoints,
        &mut processed_tx_hashes,
        &lock_prefix,
        &channel_id,
        &store,
        &self_node_id,
    );

    assert_eq!(processed, Some(0));
    assert!(!watched_outpoints.contains_key(&extra_same_prefix_out_point));
}

#[test]
fn asc_processing_handles_parent_before_child_without_candidate_cache() {
    let lock_prefix = commitment_lock_prefix();
    let channel_id: Hash256 = [9u8; 32].into();
    let parent_payment_hash = [42u8; 32];
    let child_payment_hash = [43u8; 32];
    let first_commitment_out_point = OutPoint::new([7u8; 32].pack(), 0);
    let parent_tx = tx_with_input_output_and_witness(
        first_commitment_out_point.clone(),
        settlement_lock(&lock_prefix),
        Some(settlement_witness_with_unlocks(
            &[parent_payment_hash, child_payment_hash],
            vec![Unlock {
                unlock_type: 0,
                with_preimage: false,
                signature: [0u8; 65],
                preimage: None,
            }],
        )),
    );
    let child_tx = tx_with_input_output_and_witness(
        OutPoint::new(parent_tx.calc_tx_hash(), 0),
        settlement_lock(&lock_prefix),
        Some(settlement_witness(child_payment_hash)),
    );
    let mut watched_outpoints = watched_outpoints(
        first_commitment_out_point,
        &[parent_payment_hash, child_payment_hash],
    );
    let mut processed_tx_hashes = HashSet::new();
    let store = TestWatchtowerStore::default();
    let self_node_id = NodeId::local();

    assert_eq!(
        process_watched_settlement_tx(
            &parent_tx,
            &mut watched_outpoints,
            &mut processed_tx_hashes,
            &lock_prefix,
            &channel_id,
            &store,
            &self_node_id,
        ),
        Some(0)
    );
    assert_eq!(
        process_watched_settlement_tx(
            &child_tx,
            &mut watched_outpoints,
            &mut processed_tx_hashes,
            &lock_prefix,
            &channel_id,
            &store,
            &self_node_id,
        ),
        Some(0)
    );

    assert_eq!(
        store.settled_tlcs(),
        vec![
            (channel_id, parent_payment_hash),
            (channel_id, child_payment_hash)
        ]
    );
    let settlements = store.settlements();
    assert_eq!(settlements[0].1, TLCId::Offered(0));
    assert_eq!(settlements[1].1, TLCId::Offered(1));
    assert_eq!(settlements[1].2.tlc_index, 0);
}

#[test]
fn one_pass_processing_misses_child_when_indexer_returns_child_before_parent() {
    let lock_prefix = commitment_lock_prefix();
    let channel_id: Hash256 = [9u8; 32].into();
    let parent_payment_hash = [42u8; 32];
    let child_payment_hash = [43u8; 32];
    let first_commitment_out_point = OutPoint::new([7u8; 32].pack(), 0);
    let parent_tx = tx_with_input_output_and_witness(
        first_commitment_out_point.clone(),
        settlement_lock(&lock_prefix),
        Some(settlement_witness_with_unlocks(
            &[parent_payment_hash, child_payment_hash],
            vec![Unlock {
                unlock_type: 0,
                with_preimage: false,
                signature: [0u8; 65],
                preimage: None,
            }],
        )),
    );
    let child_tx = tx_with_input_output_and_witness(
        OutPoint::new(parent_tx.calc_tx_hash(), 0),
        settlement_lock(&lock_prefix),
        Some(settlement_witness(child_payment_hash)),
    );
    let mut watched_outpoints = watched_outpoints(
        first_commitment_out_point,
        &[parent_payment_hash, child_payment_hash],
    );
    let mut processed_tx_hashes = HashSet::new();
    let store = TestWatchtowerStore::default();
    let self_node_id = NodeId::local();

    // Simulate child-before-parent order: child is skipped on first pass
    assert_eq!(
        process_watched_settlement_tx(
            &child_tx,
            &mut watched_outpoints,
            &mut processed_tx_hashes,
            &lock_prefix,
            &channel_id,
            &store,
            &self_node_id,
        ),
        None,
        "child processed before parent should return None"
    );

    // Parent is processed, adding its output to watched_outpoints
    assert_eq!(
        process_watched_settlement_tx(
            &parent_tx,
            &mut watched_outpoints,
            &mut processed_tx_hashes,
            &lock_prefix,
            &channel_id,
            &store,
            &self_node_id,
        ),
        Some(0)
    );

    // With multi-pass retry, child is retried and now succeeds
    assert_eq!(
        process_watched_settlement_tx(
            &child_tx,
            &mut watched_outpoints,
            &mut processed_tx_hashes,
            &lock_prefix,
            &channel_id,
            &store,
            &self_node_id,
        ),
        Some(0),
        "child should succeed on retry after parent is processed"
    );

    assert_eq!(
        store.settled_tlcs(),
        vec![
            (channel_id, parent_payment_hash),
            (channel_id, child_payment_hash)
        ]
    );
    let settlements = store.settlements();
    assert_eq!(settlements[0].1, TLCId::Offered(0));
    assert_eq!(settlements[1].1, TLCId::Offered(1));
}
#[derive(Clone)]
struct SettlementFeeCollector(ckb_sdk::traits::LiveCell);

#[async_trait::async_trait]
impl CellCollector for SettlementFeeCollector {
    async fn collect_live_cells_async(
        &mut self,
        _query: &CellQueryOptions,
        _apply_changes: bool,
    ) -> Result<(Vec<ckb_sdk::traits::LiveCell>, u64), ckb_sdk::traits::CellCollectorError> {
        Ok((vec![self.0.clone()], self.0.output.capacity().unpack()))
    }
    fn lock_cell(
        &mut self,
        _: OutPoint,
        _: u64,
    ) -> Result<(), ckb_sdk::traits::CellCollectorError> {
        Ok(())
    }
    fn apply_tx(
        &mut self,
        _: Transaction,
        _: u64,
    ) -> Result<(), ckb_sdk::traits::CellCollectorError> {
        Ok(())
    }
    fn reset(&mut self) {}
}

#[test]
fn test_fresh_channel_pre_tlc_commitment_builds_settlement() {
    let preceding = SettlementData {
        local_amount: 100_000_000_000,
        remote_amount: 100_000_000_000,
        tlcs: vec![],
    };
    let mut pending = preceding.clone();
    pending.local_amount -= 1_000;
    pending.tlcs.push(fiber_types::SettlementTlc {
        tlc_id: TLCId::Offered(0),
        hash_algorithm: HashAlgorithm::CkbHash,
        payment_amount: 1_000,
        payment_hash: [11u8; 32].into(),
        expiry: 60_000,
        local_key: Some(Privkey::from(&[3; 32])),
        local_key_pubkey: None,
        local_key_commitment_number: None,
        remote_key: Privkey::from(&[4; 32]).pubkey(),
    });
    let channel_data = ChannelData {
        channel_id: [9u8; 32].into(),
        funding_udt_type_script: None,
        local_settlement_key: Some(Privkey::from(&[1; 32])),
        local_settlement_key_pubkey: None,
        remote_settlement_key: Privkey::from(&[2; 32]).pubkey(),
        local_funding_pubkey: Privkey::from(&[5; 32]).pubkey(),
        remote_funding_pubkey: Privkey::from(&[6; 32]).pubkey(),
        remote_settlement_data: preceding.clone(),
        pending_remote_settlement_data: pending,
        local_settlement_data: preceding.clone(),
        revocation_data: None,
        channel_features: ChannelFeatures::V2,
    };
    let witness = settlement_data_to_witness(
        &preceding,
        true,
        channel_data.local_settlement_pubkey(),
        channel_data.remote_settlement_key,
    );
    let since = Since::new(
        SinceType::EpochNumberWithFraction,
        EpochNumberWithFraction::new(3, 0, 1).full_value(),
        true,
    )
    .value();
    let mut args =
        ckb_hash::blake2b_256(channel_data_x_only_aggregated_pubkey(&channel_data, false))[..20]
            .to_vec();
    args.extend_from_slice(&since.to_le_bytes());
    args.extend_from_slice(&1u64.to_be_bytes());
    args.extend_from_slice(&blake160(&witness).0);
    args.push(0);
    args.push(ChannelFeatures::V2.bits());
    let commitment_lock = get_script_by_contract(Contract::CommitmentLock, &args);
    assert_eq!(
        crate::tests::verified_tracked_settlement_tlcs(&commitment_lock, &channel_data, true),
        Some(Vec::new()),
        "the initial commitment must use the preceding snapshot, not the pending first TLC"
    );
    let commitment_cell = Cell {
        output: CellOutput::new_builder()
            .capacity(200_000_000_000u64)
            .lock(commitment_lock)
            .build()
            .into(),
        output_data: Some(ckb_jsonrpc_types::JsonBytes::from_vec(vec![])),
        out_point: OutPoint::new(Byte32::from([8u8; 32]), 0).into(),
        block_number: 1u64.into(),
        tx_index: 1u32.into(),
    };
    let signer = LocalSigner::new(SecretKey::from_slice(&[7u8; 32]).unwrap());
    let mut collector = SettlementFeeCollector(ckb_sdk::traits::LiveCell {
        output: CellOutput::new_builder()
            .capacity(200_000_000_000u64)
            .lock(get_script_by_contract(
                Contract::Secp256k1Lock,
                signer.pubkey_hash(),
            ))
            .build(),
        output_data: Default::default(),
        out_point: OutPoint::new(Byte32::from([7u8; 32]), 0),
        block_number: 1,
        tx_index: 1,
    });
    let store = TestWatchtowerStore::default();
    store
        .channels
        .lock()
        .unwrap()
        .push((NodeId::local(), channel_data.clone()));
    // Supply the correct empty TLC mapping independently so this catches the builder
    // reselecting the pending snapshot even after snapshot verification is repaired.
    let tx = build_settlement_tx(
        &Default::default(),
        commitment_cell,
        EpochNumberWithFraction::new(10, 0, 1),
        EpochNumberWithFraction::new(13, 0, 1),
        0,
        &NodeId::local(),
        true,
        channel_data,
        &preceding,
        None,
        &[],
        &signer,
        &mut collector,
        &store,
    )
    .expect("build settlement")
    .expect("mature pre-TLC commitment must settle");
    let actual = tx.witnesses().get(0).unwrap().raw_data();
    let offset = XUDT_COMPATIBLE_WITNESS.len() + 1;
    assert_eq!(&actual[offset..offset + witness.len()], witness.as_slice());
    let remaining_capacity: u64 = tx.outputs().get(0).unwrap().capacity().unpack();
    assert_eq!(remaining_capacity, 100_000_000_000);
}

pub(crate) fn expire_external_signing_requests<S: WatchtowerStore>(
    events: &crate::signing::SigningEvents,
    store: &S,
    channels: &[(NodeId, ChannelData)],
    now_ms: u64,
) {
    for (node, channel) in channels {
        crate::watchtower::actor::expire_channel_external_signing_requests(
            events,
            store,
            node,
            &channel.channel_id,
            now_ms,
        );
    }
}

#[test]
fn test_clamp_watchtower_fee_rate_enforces_ceiling() {
    assert_eq!(
        clamp_watchtower_fee_rate(1_000, 5_000, 10_000),
        (5_000, 10_000)
    );
    assert_eq!(
        clamp_watchtower_fee_rate(1_000, 50_000, 10_000),
        (10_000, 10_000)
    );
    // If configured_fee_rate already exceeds max_fee_rate, keep configured_fee_rate.
    assert_eq!(
        clamp_watchtower_fee_rate(20_000, 50_000, 10_000),
        (20_000, 20_000)
    );
}

#[test]
fn test_pending_settlement_does_not_match_revocation_in_flight_check() {
    let commitment_outpoint = OutPoint::new([0x11; 32].pack(), 0);
    let tracked = (Hash256::from([0x11; 32]), 0u32);
    let store = MemSweeperStore::default();
    let settlement_target = crate::ckb::BumpTarget {
        parent_tx_hash: [0x22; 32].into(),
        parent_size: 500,
        parent_fee: Some(1_000),
        bump_output_index: 1,
        bump_output_capacity: 10_000_000_000,
        tracked_input: Some(tracked),
        is_revocation: false,
        suppressed: false,
        registered_at_ms: 1_000,
        bump_count: 0,
        current_child: None,
        pending_child: None,
        unknown_since_ms: None,
    };
    store.insert_bump_target(settlement_target);

    // Settlement check sees the pending settlement.
    assert_eq!(
        matching_in_flight_watchtower_targets(&store, &commitment_outpoint, false).len(),
        1
    );
    // Revocation check must NOT be suppressed by a pending settlement.
    assert!(matching_in_flight_watchtower_targets(&store, &commitment_outpoint, true).is_empty());

    // Even when suppressed, settlement check still sees it while revocation check ignores it.
    let mut suppressed_settlement = store.get_bump_target(&[0x22; 32].into()).unwrap();
    suppressed_settlement.suppressed = true;
    store.insert_bump_target(suppressed_settlement);
    assert_eq!(
        matching_in_flight_watchtower_targets(&store, &commitment_outpoint, false).len(),
        1
    );
    assert!(matching_in_flight_watchtower_targets(&store, &commitment_outpoint, true).is_empty());

    let revocation_target = crate::ckb::BumpTarget {
        parent_tx_hash: [0x33; 32].into(),
        parent_size: 500,
        parent_fee: Some(1_000),
        bump_output_index: 1,
        bump_output_capacity: 10_000_000_000,
        tracked_input: Some(tracked),
        is_revocation: true,
        suppressed: false,
        registered_at_ms: 2_000,
        bump_count: 0,
        current_child: None,
        pending_child: None,
        unknown_since_ms: None,
    };
    store.insert_bump_target(revocation_target);

    // Once a revocation tx itself is in flight, revocation check sees it.
    let revocation_matches =
        matching_in_flight_watchtower_targets(&store, &commitment_outpoint, true);
    assert_eq!(revocation_matches.len(), 1);
    assert_eq!(revocation_matches[0].parent_tx_hash, [0x33; 32].into());
}

#[derive(Clone)]
struct RecordingCellCollector {
    cell: ckb_sdk::traits::LiveCell,
    collected_count: Arc<Mutex<usize>>,
    locked_cells: Arc<Mutex<Vec<OutPoint>>>,
}

impl RecordingCellCollector {
    fn new(cell: ckb_sdk::traits::LiveCell) -> Self {
        Self {
            cell,
            collected_count: Arc::new(Mutex::new(0)),
            locked_cells: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

#[async_trait::async_trait]
impl CellCollector for RecordingCellCollector {
    async fn collect_live_cells_async(
        &mut self,
        _query: &CellQueryOptions,
        _apply_changes: bool,
    ) -> Result<(Vec<ckb_sdk::traits::LiveCell>, u64), ckb_sdk::traits::CellCollectorError> {
        *self.collected_count.lock().unwrap() += 1;
        Ok((
            vec![self.cell.clone()],
            self.cell.output.capacity().unpack(),
        ))
    }
    fn lock_cell(
        &mut self,
        out_point: OutPoint,
        _: u64,
    ) -> Result<(), ckb_sdk::traits::CellCollectorError> {
        self.locked_cells.lock().unwrap().push(out_point);
        Ok(())
    }
    fn apply_tx(
        &mut self,
        _: Transaction,
        _: u64,
    ) -> Result<(), ckb_sdk::traits::CellCollectorError> {
        Ok(())
    }
    fn reset(&mut self) {}
}

fn make_test_fee_cell(
    signer: &LocalSigner,
    capacity: u64,
    tx_byte: u8,
) -> ckb_sdk::traits::LiveCell {
    ckb_sdk::traits::LiveCell {
        output: CellOutput::new_builder()
            .capacity(capacity)
            .lock(get_script_by_contract(
                Contract::Secp256k1Lock,
                signer.pubkey_hash(),
            ))
            .build(),
        output_data: Default::default(),
        out_point: OutPoint::new(Byte32::from([tx_byte; 32]), 0),
        block_number: 1,
        tx_index: 1,
    }
}

fn make_test_revocation_data(output_capacity: u64, signer: &LocalSigner) -> RevocationData {
    RevocationData {
        commitment_number: 5,
        aggregated_signature: musig2::CompactSignature::from_bytes(&[1u8; 64]).unwrap(),
        output: CellOutput::new_builder()
            .capacity(output_capacity)
            .lock(get_script_by_contract(
                Contract::Secp256k1Lock,
                signer.pubkey_hash(),
            ))
            .build(),
        output_data: Bytes::default(),
    }
}

#[test]
fn test_build_revocation_tx_rejects_inflated_output_capacity() {
    let signer = LocalSigner::new(SecretKey::from_slice(&[7u8; 32]).unwrap());
    let commitment_outpoint = OutPoint::new(Byte32::from([0x11; 32]), 0);
    let commitment_capacity = 200_000_000_000u64;
    let mut collector =
        RecordingCellCollector::new(make_test_fee_cell(&signer, 100_000_000_000, 0x22));

    // Inflated output capacity (even by 1 shannon) must be rejected before collecting hot-wallet cells.
    let inflated = make_test_revocation_data(commitment_capacity + 1, &signer);
    let err = build_revocation_tx(
        commitment_outpoint.clone(),
        commitment_capacity,
        inflated,
        [0x33; 32],
        &signer,
        &mut collector,
        1_000,
        None,
    )
    .expect_err("inflated revocation output capacity must be rejected");
    assert!(
        err.to_string().contains("exceeds commitment cell capacity"),
        "unexpected error: {err}"
    );
    assert_eq!(
        *collector.collected_count.lock().unwrap(),
        0,
        "must reject before collecting any hot-wallet cells"
    );

    // Exact commitment capacity succeeds and change = fee_input_cap - fee.
    let valid = make_test_revocation_data(commitment_capacity, &signer);
    let tx = build_revocation_tx(
        commitment_outpoint,
        commitment_capacity,
        valid,
        [0x33; 32],
        &signer,
        &mut collector,
        1_000,
        None,
    )
    .expect("exact commitment capacity must succeed");
    assert_eq!(tx.outputs().len(), 2);
    let rev_cap: u64 = tx.outputs().get(0).unwrap().capacity().unpack();
    let change_cap: u64 = tx.outputs().get(1).unwrap().capacity().unpack();
    assert_eq!(rev_cap, commitment_capacity);
    let expected_fee = FeeCalculator::new(1_000).fee(tx.data().serialized_size_in_block() as u64);
    assert_eq!(change_cap, 100_000_000_000 - expected_fee);
}

#[test]
fn test_compute_revocation_fee_rbf_replaces_settlement_and_child() {
    let rbf = RevocationRbfContext {
        min_pool_fee_rate: 1_000,
        min_rbf_rate: 1_000,
        max_fee_rate: 15_000,
        conflicts: vec![InFlightConflict {
            parent_fee: 1_000,
            parent_size: 500,
            parent_min_replace_fee: Some(6_500),
            active_children: vec![(5_000, 300)],
        }],
    };
    // Revocation tx is larger than parent (700B vs 500B).
    // Required fee: max(parent_fee+child_fee+pool_inc = 6700, mrf+extra_size_fee = 6700,
    // parent_rate_min = 1401, pkg_rate_min = 5251) = 6700 <= max_fee (10500).
    let fee = compute_revocation_fee(1_000, 700, Some(&rbf)).expect("RBF fee within ceiling");
    assert_eq!(fee, 6_700);

    // When `parent_min_replace_fee` is None (e.g. Status::Proposed), conflict fees + pool increment
    // still ensure RBF replacement succeeds.
    let rbf_proposed = RevocationRbfContext {
        min_pool_fee_rate: 1_000,
        min_rbf_rate: 1_000,
        max_fee_rate: 15_000,
        conflicts: vec![InFlightConflict {
            parent_fee: 1_000,
            parent_size: 500,
            parent_min_replace_fee: None,
            active_children: vec![(5_000, 300)],
        }],
    };
    let fee_proposed =
        compute_revocation_fee(1_000, 700, Some(&rbf_proposed)).expect("Proposed RBF fee");
    assert_eq!(fee_proposed, 6_700);

    // If required RBF fee exceeds max_fee_rate ceiling, return an error instead of draining wallet.
    let rbf_capped = RevocationRbfContext {
        min_pool_fee_rate: 1_000,
        min_rbf_rate: 1_000,
        max_fee_rate: 5_000, // max_fee for 700B = 3500 < 6700
        conflicts: rbf.conflicts.clone(),
    };
    let err = compute_revocation_fee(1_000, 700, Some(&rbf_capped))
        .expect_err("RBF fee above ceiling must be rejected");
    assert!(
        err.to_string().contains("exceeds max fee"),
        "unexpected error: {err}"
    );
}

#[test]
fn test_compute_revocation_fee_uses_min_rbf_rate_above_min_pool_fee_rate() {
    // min_rbf_rate = 1_500 > min_pool_fee_rate = 1_000:
    // (500 fee, 500 B) settlement -> 700 B revocation.
    // Using min_pool_fee_rate would underpay at 1_450 (with mrf) / 1_200 (without mrf).
    // Using min_rbf_rate requires >= 1_550 for both parent_min_replace_fee = Some(1_250) and None.
    let rbf_with_mrf = RevocationRbfContext {
        min_pool_fee_rate: 1_000,
        min_rbf_rate: 1_500,
        max_fee_rate: 10_000,
        conflicts: vec![InFlightConflict {
            parent_fee: 500,
            parent_size: 500,
            parent_min_replace_fee: Some(1_250),
            active_children: vec![],
        }],
    };
    let fee_with_mrf =
        compute_revocation_fee(1_000, 700, Some(&rbf_with_mrf)).expect("RBF fee with mrf");
    assert!(
        fee_with_mrf >= 1_550,
        "expected fee >= 1_550 using min_rbf_rate, got {fee_with_mrf}"
    );

    let rbf_without_mrf = RevocationRbfContext {
        min_pool_fee_rate: 1_000,
        min_rbf_rate: 1_500,
        max_fee_rate: 10_000,
        conflicts: vec![InFlightConflict {
            parent_fee: 500,
            parent_size: 500,
            parent_min_replace_fee: None,
            active_children: vec![],
        }],
    };
    let fee_without_mrf =
        compute_revocation_fee(1_000, 700, Some(&rbf_without_mrf)).expect("RBF fee without mrf");
    assert!(
        fee_without_mrf >= 1_550,
        "expected fee >= 1_550 using min_rbf_rate without mrf, got {fee_without_mrf}"
    );
}

#[test]
fn test_compute_revocation_fee_uses_ceiling_division_for_min_rbf_rate() {
    let parent_fee = 1_000;

    // 501 B -> 502 B at min_rbf_rate = 1_500 with parent_min_replace_fee = Some(parent_fee + 751):
    // extra_fee = ceil(1_500 * 1 / 1_000) = 2 (floor would give 1 -> parent_fee + 752).
    let rbf = RevocationRbfContext {
        min_pool_fee_rate: 1_000,
        min_rbf_rate: 1_500,
        max_fee_rate: 10_000,
        conflicts: vec![InFlightConflict {
            parent_fee,
            parent_size: 501,
            parent_min_replace_fee: Some(parent_fee + 751),
            active_children: vec![],
        }],
    };
    let fee = compute_revocation_fee(1_000, 502, Some(&rbf)).expect("RBF fee");
    assert!(
        fee >= parent_fee + 753,
        "expected fee >= {} with ceiling division, got {fee}",
        parent_fee + 753
    );

    // mrf-dominant case: catches floor division on extra_fee even when pool_increment is smaller.
    // extra_size = 1 B -> ceil(1_500 * 1 / 1_000) = 2, whereas FeeCalculator::fee floors to 1.
    let rbf_mrf_dominant = RevocationRbfContext {
        min_pool_fee_rate: 1_000,
        min_rbf_rate: 1_500,
        max_fee_rate: 20_000,
        conflicts: vec![InFlightConflict {
            parent_fee,
            parent_size: 501,
            parent_min_replace_fee: Some(parent_fee + 5_000),
            active_children: vec![],
        }],
    };
    let fee_mrf_dominant =
        compute_revocation_fee(1_000, 502, Some(&rbf_mrf_dominant)).expect("mrf-dominant RBF fee");
    assert_eq!(
        fee_mrf_dominant,
        parent_fee + 5_002,
        "extra_fee must use ceiling division (ceil(1.5) = 2)"
    );

    // pool_increment ceiling case: 501 B at 1_500 shannons/KB -> ceil(751.5) = 752 (floor gives 751).
    let rbf_pool_inc = RevocationRbfContext {
        min_pool_fee_rate: 1_000,
        min_rbf_rate: 1_500,
        max_fee_rate: 10_000,
        conflicts: vec![InFlightConflict {
            parent_fee,
            parent_size: 501,
            parent_min_replace_fee: None,
            active_children: vec![],
        }],
    };
    let fee_pool_inc =
        compute_revocation_fee(1_000, 501, Some(&rbf_pool_inc)).expect("pool_increment RBF fee");
    assert_eq!(
        fee_pool_inc,
        parent_fee + 752,
        "pool_increment must use ceiling division (ceil(751.5) = 752)"
    );
}

#[test]
fn test_build_revocation_tx_pays_rbf_fee_for_in_flight_settlement() {
    let signer = LocalSigner::new(SecretKey::from_slice(&[8u8; 32]).unwrap());
    let commitment_outpoint = OutPoint::new(Byte32::from([0x12; 32]), 0);
    let commitment_capacity = 200_000_000_000u64;
    let fee_input_capacity = 100_000_000_000u64;
    let mut collector =
        RecordingCellCollector::new(make_test_fee_cell(&signer, fee_input_capacity, 0x23));

    let rbf = RevocationRbfContext {
        min_pool_fee_rate: 1_000,
        min_rbf_rate: 1_000,
        max_fee_rate: 100_000,
        conflicts: vec![InFlightConflict {
            parent_fee: 2_000,
            parent_size: 500,
            parent_min_replace_fee: Some(12_500),
            active_children: vec![(10_000, 350)],
        }],
    };
    let rev_data = make_test_revocation_data(commitment_capacity, &signer);
    let tx = build_revocation_tx(
        commitment_outpoint,
        commitment_capacity,
        rev_data,
        [0x44; 32],
        &signer,
        &mut collector,
        1_000,
        Some(&rbf),
    )
    .expect("RBF revocation tx must build");
    let tx_size = tx.data().serialized_size_in_block() as u64;
    let change_cap: u64 = tx.outputs().get(1).unwrap().capacity().unpack();
    let paid_fee = fee_input_capacity - change_cap;
    let expected_fee = compute_revocation_fee(1_000, tx_size, Some(&rbf)).unwrap();
    assert_eq!(paid_fee, expected_fee);
    assert!(
        paid_fee >= 12_000 + FeeCalculator::new(1_000).fee(tx_size),
        "paid fee {paid_fee} must cover settlement + child + min_fee({tx_size})"
    );
}

#[test]
fn test_collect_revocation_rbf_context_filters_non_mempool_and_handles_rpc_err() {
    let settlement_hash: Hash256 = [0x41; 32].into();
    let child_hash: Hash256 = [0x42; 32].into();
    let pending_child_hash: Hash256 = [0x44; 32].into();
    let dead_settlement_hash: Hash256 = [0x43; 32].into();
    let tracked = (Hash256::from([0x11; 32]), 0u32);

    let targets = vec![
        crate::ckb::BumpTarget {
            parent_tx_hash: settlement_hash,
            parent_size: 500,
            parent_fee: Some(1_000),
            bump_output_index: 1,
            bump_output_capacity: 10_000_000_000,
            tracked_input: Some(tracked),
            is_revocation: false,
            suppressed: false,
            registered_at_ms: 1_000,
            bump_count: 1,
            current_child: Some(crate::ckb::sweeper::ChildBumpState {
                tx_hash: child_hash,
                fee: 4_000,
                size: 300,
                extra_fee_inputs: vec![],
                sent_at_ms: 2_000,
            }),
            pending_child: Some(crate::ckb::sweeper::ChildBumpState {
                tx_hash: pending_child_hash,
                fee: 6_000,
                size: 320,
                extra_fee_inputs: vec![],
                sent_at_ms: 3_000,
            }),
            unknown_since_ms: None,
        },
        crate::ckb::BumpTarget {
            parent_tx_hash: dead_settlement_hash,
            parent_size: 500,
            parent_fee: Some(1_000),
            bump_output_index: 1,
            bump_output_capacity: 10_000_000_000,
            tracked_input: Some(tracked),
            is_revocation: false,
            suppressed: false,
            registered_at_ms: 1_000,
            bump_count: 0,
            current_child: None,
            pending_child: None,
            unknown_since_ms: None,
        },
    ];

    // Case 1: pending_child replaced current_child in mempool -> picks pending_child.
    let lookup =
        collect_revocation_rbf_context_with_lookup(&targets, 1_000, 1_500, 50_000, |hash| {
            if *hash == settlement_hash {
                Ok(Some(TxPoolEntryInfo {
                    status: Status::Pending,
                    fee: Some(1_200),
                    min_replace_fee: Some(7_700),
                }))
            } else if *hash == pending_child_hash {
                Ok(Some(TxPoolEntryInfo {
                    status: Status::Pending,
                    fee: Some(6_000),
                    min_replace_fee: Some(6_320),
                }))
            } else {
                Ok(Some(TxPoolEntryInfo {
                    status: Status::Rejected,
                    fee: None,
                    min_replace_fee: None,
                }))
            }
        });
    assert!(!lookup.had_rpc_error);
    assert_eq!(lookup.context.min_rbf_rate, 1_500);
    assert_eq!(lookup.context.conflicts.len(), 1);
    assert_eq!(lookup.context.conflicts[0].parent_fee, 1_200);
    assert_eq!(
        lookup.context.conflicts[0].parent_min_replace_fee,
        Some(7_700)
    );
    assert_eq!(
        lookup.context.conflicts[0].active_children,
        vec![(6_000, 320)]
    );

    // Case 2: Transient RPC error falls back conservatively to the highest-fee tracked child
    // without double-counting current_child + pending_child.
    let fallback_lookup = collect_revocation_rbf_context_with_lookup(
        &targets[..1],
        1_000,
        1_500,
        50_000,
        |_| Err(()),
    );
    assert!(fallback_lookup.had_rpc_error);
    assert_eq!(fallback_lookup.context.conflicts.len(), 1);
    assert_eq!(fallback_lookup.context.conflicts[0].parent_fee, 1_000);
    assert_eq!(
        fallback_lookup.context.conflicts[0].active_children,
        vec![(6_000, 320)]
    );
}

#[test]
fn test_suppressed_settlement_in_sweeper_store_preserves_rbf_across_retries_and_restarts() {
    let commitment_outpoint = OutPoint::new(Byte32::from([0x61; 32]), 0);
    let settlement_hash: Hash256 = [0x62; 32].into();
    let tracked = (Hash256::from([0x61; 32]), 0u32);
    let store = MemSweeperStore::default();
    let settlement_target = crate::ckb::BumpTarget {
        parent_tx_hash: settlement_hash,
        parent_size: 500,
        parent_fee: Some(1_000),
        bump_output_index: 1,
        bump_output_capacity: 10_000_000_000,
        tracked_input: Some(tracked),
        is_revocation: false,
        suppressed: false,
        registered_at_ms: 1_000,
        bump_count: 1,
        current_child: None,
        pending_child: None,
        unknown_since_ms: None,
    };
    store.insert_bump_target(settlement_target);

    // Tick 1: revocation discovers the settlement and suppresses it persistently instead of deleting it.
    let tick1_targets = obsolete_settlement_targets(&store, &commitment_outpoint);
    assert_eq!(tick1_targets.len(), 1);
    suppress_obsolete_settlements(None, Some(&store), &commitment_outpoint, &tick1_targets);
    assert!(
        store.get_bump_target(&settlement_hash).unwrap().suppressed,
        "settlement must remain persisted with suppressed = true"
    );

    // Ambiguous send failure (timeout + status RPC Err(())) must NOT remove the suppressed settlement.
    assert!(!should_remove_suppressed_settlements_after_send_error(
        LocalSendTxErrorAction::HoldAndRegisterSweeperAmbiguous
    ));
    assert!(!should_remove_suppressed_settlements_after_send_error(
        LocalSendTxErrorAction::ReleaseHold
    ));

    // Tick 2 (or after a full node restart reading fresh from sweeper_store):
    // obsolete_settlement_targets still returns the suppressed settlement so full RBF is computed.
    let tick2_targets = obsolete_settlement_targets(&store, &commitment_outpoint);
    assert_eq!(tick2_targets.len(), 1);
    assert!(tick2_targets[0].suppressed);
    let tick2_lookup =
        collect_revocation_rbf_context_with_lookup(&tick2_targets, 1_000, 1_500, 50_000, |hash| {
            assert_eq!(*hash, settlement_hash);
            Ok(Some(TxPoolEntryInfo {
                status: Status::Pending,
                fee: Some(1_000),
                min_replace_fee: Some(9_500),
            }))
        });
    assert_eq!(tick2_lookup.context.conflicts.len(), 1);
    let tick2_fee =
        compute_revocation_fee(1_000, 700, Some(&tick2_lookup.context)).expect("RBF fee");
    assert!(
        tick2_fee >= 9_800,
        "Tick 2 / post-restart must still pay full min_rbf_rate RBF fee, got {tick2_fee}"
    );

    // Once revocation succeeds or is confirmed in mempool/on-chain, suppressed settlement is removed.
    assert!(should_remove_suppressed_settlements_after_send_error(
        LocalSendTxErrorAction::HoldAndRegisterSweeperConfirmed
    ));
    assert!(should_remove_suppressed_settlements_after_send_error(
        LocalSendTxErrorAction::HoldOnly
    ));
    remove_suppressed_settlements(None, Some(&store), &commitment_outpoint, true);
    assert!(obsolete_settlement_targets(&store, &commitment_outpoint).is_empty());
}

#[test]
fn test_build_revocation_tx_releases_watchtower_holds_on_error() {
    let signer = LocalSigner::new(SecretKey::from_slice(&[10u8; 32]).unwrap());
    let commitment_outpoint = OutPoint::new(Byte32::from([0x71; 32]), 0);
    let commitment_capacity = 200_000_000_000u64;
    // Fee cell is too small (1 CKB < 61 CKB change min capacity) so build_revocation_tx fails
    // with "Not enough capacity" AFTER collect_live_cells holds it.
    let tiny_fee_cell = make_test_fee_cell(&signer, 100_000_000, 0x72);
    let tiny_outpoint = tiny_fee_cell.out_point.clone();

    #[derive(Clone)]
    struct HoldingCollector(ckb_sdk::traits::LiveCell);
    #[async_trait::async_trait]
    impl CellCollector for HoldingCollector {
        async fn collect_live_cells_async(
            &mut self,
            _query: &CellQueryOptions,
            _apply_changes: bool,
        ) -> Result<(Vec<ckb_sdk::traits::LiveCell>, u64), ckb_sdk::traits::CellCollectorError>
        {
            crate::ckb::held_cells::hold_for_watchtower(
                std::iter::once(self.0.out_point.clone()),
                crate::now_timestamp_as_millis_u64(),
            );
            Ok((vec![self.0.clone()], self.0.output.capacity().unpack()))
        }
        fn lock_cell(
            &mut self,
            _: OutPoint,
            _: u64,
        ) -> Result<(), ckb_sdk::traits::CellCollectorError> {
            Ok(())
        }
        fn apply_tx(
            &mut self,
            _: Transaction,
            _: u64,
        ) -> Result<(), ckb_sdk::traits::CellCollectorError> {
            Ok(())
        }
        fn reset(&mut self) {}
    }

    let mut collector = HoldingCollector(tiny_fee_cell);
    let rev_data = make_test_revocation_data(commitment_capacity, &signer);
    let err = build_revocation_tx(
        commitment_outpoint,
        commitment_capacity,
        rev_data,
        [0x73; 32],
        &signer,
        &mut collector,
        1_000,
        None,
    )
    .expect_err("tiny fee cell must fail with Not enough capacity");
    assert!(err.to_string().contains("Not enough capacity"));

    // Verify the held cell was released (lock_held must NOT lock tiny_outpoint).
    let mut probe = RecordingCellCollector::new(make_test_fee_cell(&signer, 100_000_000_000, 0x74));
    crate::ckb::held_cells::lock_held(&mut probe, crate::now_timestamp_as_millis_u64()).unwrap();
    assert!(
        !probe.locked_cells.lock().unwrap().contains(&tiny_outpoint),
        "failed build_revocation_tx must release watchtower hold on collected fee cells"
    );
}

#[test]
fn test_classify_local_send_tx_error_handles_1107_and_ambiguous_errors() {
    let dup_err = ckb_sdk::RpcError::Rpc(jsonrpc_core::Error {
        code: jsonrpc_core::ErrorCode::ServerError(-1107),
        message: "PoolRejectedDuplicatedTransaction".to_string(),
        data: None,
    });
    assert_eq!(
        classify_local_send_tx_error(&dup_err, || panic!("should not query RPC on -1107")),
        LocalSendTxErrorAction::HoldAndRegisterSweeperConfirmed
    );

    let rbf_err = ckb_sdk::RpcError::Rpc(jsonrpc_core::Error {
        code: jsonrpc_core::ErrorCode::ServerError(-1111),
        message: "PoolRejectedRBF".to_string(),
        data: None,
    });
    assert_eq!(
        classify_local_send_tx_error(&rbf_err, || panic!("should not query RPC on -1111")),
        LocalSendTxErrorAction::ReleaseHold
    );

    let timeout_err = ckb_sdk::RpcError::Other(anyhow!("request timed out"));
    assert_eq!(
        classify_local_send_tx_error(&timeout_err, || Ok(None)),
        LocalSendTxErrorAction::ReleaseHold
    );
    assert_eq!(
        classify_local_send_tx_error(&timeout_err, || Ok(Some(Status::Rejected))),
        LocalSendTxErrorAction::ReleaseHold
    );
    assert_eq!(
        classify_local_send_tx_error(&timeout_err, || Ok(Some(Status::Unknown))),
        LocalSendTxErrorAction::ReleaseHold
    );
    assert_eq!(
        classify_local_send_tx_error(&timeout_err, || Ok(Some(Status::Pending))),
        LocalSendTxErrorAction::HoldAndRegisterSweeperConfirmed
    );
    assert_eq!(
        classify_local_send_tx_error(&timeout_err, || Ok(Some(Status::Proposed))),
        LocalSendTxErrorAction::HoldAndRegisterSweeperConfirmed
    );
    // Transient timeout + get_transaction Err(()) must stay ambiguous (distinct from confirmed).
    let ambiguous_action = classify_local_send_tx_error(&timeout_err, || Err(()));
    assert_eq!(
        ambiguous_action,
        LocalSendTxErrorAction::HoldAndRegisterSweeperAmbiguous
    );
    assert!(!should_remove_suppressed_settlements_after_send_error(
        ambiguous_action
    ));
    assert_eq!(
        classify_local_send_tx_error(&timeout_err, || Ok(Some(Status::Committed))),
        LocalSendTxErrorAction::HoldOnly
    );
}

#[test]
fn test_handle_local_send_tx_error_holds_on_1107_and_timeout_and_releases_on_absent() {
    let signer = LocalSigner::new(SecretKey::from_slice(&[9u8; 32]).unwrap());
    let commitment_outpoint = OutPoint::new(Byte32::from([0x51; 32]), 0);
    let fee_cell = make_test_fee_cell(&signer, 100_000_000_000, 0x52);
    let tx = Transaction::default()
        .as_advanced_builder()
        .input(
            CellInput::new_builder()
                .previous_output(commitment_outpoint.clone())
                .build(),
        )
        .input(
            CellInput::new_builder()
                .previous_output(fee_cell.out_point.clone())
                .build(),
        )
        .build();

    // Case 1: -1107 must call hold_sent (locking inputs in collector) and return Confirmed.
    let mut collector = RecordingCellCollector::new(fee_cell.clone());
    let dup_err = ckb_sdk::RpcError::Rpc(jsonrpc_core::Error {
        code: jsonrpc_core::ErrorCode::ServerError(-1107),
        message: "PoolRejectedDuplicatedTransaction".to_string(),
        data: None,
    });
    let action = handle_local_send_tx_error_with_lookup(
        &tx,
        &dup_err,
        &mut collector,
        None,
        commitment_outpoint.clone(),
        true,
        || panic!("should not query RPC on -1107"),
    );
    assert_eq!(
        action,
        LocalSendTxErrorAction::HoldAndRegisterSweeperConfirmed
    );
    assert_eq!(
        collector.locked_cells.lock().unwrap().len(),
        2,
        "-1107 must call hold_sent and lock tx inputs"
    );

    // Case 2: timeout + status check failure must keep hold (call hold_sent) and return Ambiguous.
    let mut collector2 = RecordingCellCollector::new(fee_cell.clone());
    let timeout_err = ckb_sdk::RpcError::Other(anyhow!("timed out"));
    let action2 = handle_local_send_tx_error_with_lookup(
        &tx,
        &timeout_err,
        &mut collector2,
        None,
        commitment_outpoint.clone(),
        false,
        || Err(()),
    );
    assert_eq!(
        action2,
        LocalSendTxErrorAction::HoldAndRegisterSweeperAmbiguous
    );
    assert_eq!(
        collector2.locked_cells.lock().unwrap().len(),
        2,
        "ambiguous error with failed status check must keep holds"
    );

    // Case 3: timeout + CKB confirms absent (Ok(None)) releases hold without locking.
    let mut collector3 = RecordingCellCollector::new(fee_cell);
    let action3 = handle_local_send_tx_error_with_lookup(
        &tx,
        &timeout_err,
        &mut collector3,
        None,
        commitment_outpoint,
        false,
        || Ok(None),
    );
    assert_eq!(action3, LocalSendTxErrorAction::ReleaseHold);
    assert!(
        collector3.locked_cells.lock().unwrap().is_empty(),
        "confirmed absent tx must release holds and not lock"
    );
}
