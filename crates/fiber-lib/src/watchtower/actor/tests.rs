use std::sync::Mutex;

use fiber_types::SettlementKey;

use ckb_types::{core::ScriptHashType, packed::Byte32, prelude::*};
use fiber_types::TLCId;
use secp256k1::SecretKey;

use crate::fiber::onchain_tlc_reconcile::OnChainTlcSettlement;

use super::*;

#[derive(Default)]
struct TestWatchtowerStore {
    channels: Mutex<Vec<(NodeId, ChannelData)>>,
    settlements: Mutex<Vec<(Hash256, TLCId, OnChainTlcSettlement)>>,
    preimages: Mutex<Vec<(NodeId, Hash256, Hash256)>>,
    registered_features: Mutex<Vec<ChannelFeatures>>,
    signers:
        Mutex<std::collections::HashMap<(NodeId, Hash256), fiber_types::WatchtowerSignerState>>,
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
        node_id: &NodeId,
        channel_id: &Hash256,
    ) -> fiber_types::WatchtowerSignerState {
        self.signers
            .lock()
            .expect("lock poisoned")
            .get(&(node_id.clone(), *channel_id))
            .cloned()
            .unwrap_or(fiber_types::WatchtowerSignerState::Internal)
    }

    fn put_watchtower_signer(
        &self,
        node_id: &NodeId,
        channel_id: &Hash256,
        state: fiber_types::WatchtowerSignerState,
    ) {
        self.signers
            .lock()
            .expect("lock poisoned")
            .insert((node_id.clone(), *channel_id), state);
    }

    fn update_watchtower_signer<R, E>(
        &self,
        node_id: &NodeId,
        channel_id: &Hash256,
        update: impl FnOnce(&mut fiber_types::WatchtowerSignerState) -> Result<R, E>,
    ) -> Result<R, E> {
        let mut signers = self.signers.lock().expect("lock poisoned");
        let entry = signers
            .entry((node_id.clone(), *channel_id))
            .or_insert(fiber_types::WatchtowerSignerState::Internal);
        update(entry)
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

fn commitment_lock_with_witness(prefix: &Script, witness_body: &[u8], settled_flag: u8) -> Script {
    let mut args = prefix.args().raw_data().to_vec();
    args.extend_from_slice(&blake160(witness_body).0);
    args.push(settled_flag);
    args.push(ChannelFeatures::V2.bits());
    prefix.clone().as_builder().args(args.pack()).build()
}

fn settlement_lock(prefix: &Script) -> Script {
    let mut args = prefix.args().raw_data().to_vec();
    args.extend_from_slice(&[3u8; 20]);
    args.push(1);
    args.push(ChannelFeatures::V2.bits());
    prefix.clone().as_builder().args(args.pack()).build()
}

fn build_settlement_witness_parts(
    payment_hashes: &[[u8; 32]],
    remote_pubkey_hash: [u8; 20],
    remote_amount: u128,
    local_pubkey_hash: [u8; 20],
    local_amount: u128,
    unlocks: Vec<Unlock>,
) -> (SettlementWitness, Vec<u8>) {
    let sw = SettlementWitness {
        pending_htlc_count: payment_hashes.len(),
        pending_htlcs: payment_hashes
            .iter()
            .enumerate()
            .map(|(index, prefix)| {
                test_htlc(tracked_tlc(*prefix, index as u64).payment_hash.into())
            })
            .collect(),
        settlement_remote_pubkey_hash: remote_pubkey_hash,
        settlement_remote_amount: remote_amount,
        settlement_local_pubkey_hash: local_pubkey_hash,
        settlement_local_amount: local_amount,
        unlocks: unlocks.clone(),
    };
    let mut witness = [
        XUDT_COMPATIBLE_WITNESS.as_slice(),
        &[unlocks.len() as u8],
        sw.to_witness().as_slice(),
    ]
    .concat();
    for unlock in unlocks {
        witness.extend_from_slice(&unlock.to_witness());
    }
    (sw, witness)
}

fn next_commitment_lock(prefix: &Script, sw: &SettlementWitness) -> Script {
    let mut next_sw = sw.clone();
    assert!(next_sw.update(), "valid unlocks for next commitment lock");
    commitment_lock_with_witness(prefix, &next_sw.to_witness(), 1)
}

fn watched_ckb_cell(
    prefix: &Script,
    sw: &SettlementWitness,
    capacity: u64,
    tracked_tlcs: Vec<TrackedSettlementTlc>,
    settled_flag: u8,
) -> WatchedCommitmentCell {
    let output = CellOutput::new_builder()
        .capacity(capacity)
        .lock(commitment_lock_with_witness(
            prefix,
            &sw.to_witness(),
            settled_flag,
        ))
        .build();
    WatchedCommitmentCell {
        output,
        output_data: Bytes::default(),
        tracked_tlcs,
    }
}

fn watched_udt_cell(
    prefix: &Script,
    sw: &SettlementWitness,
    capacity: u64,
    udt_type: Script,
    udt_amount: u128,
    tracked_tlcs: Vec<TrackedSettlementTlc>,
    settled_flag: u8,
) -> WatchedCommitmentCell {
    let output = CellOutput::new_builder()
        .capacity(capacity)
        .lock(commitment_lock_with_witness(
            prefix,
            &sw.to_witness(),
            settled_flag,
        ))
        .type_(Some(udt_type).pack())
        .build();
    WatchedCommitmentCell {
        output,
        output_data: udt_amount.to_le_bytes().to_vec().pack(),
        tracked_tlcs,
    }
}

fn unlock(unlock_type: u8) -> Unlock {
    Unlock {
        unlock_type,
        with_preimage: false,
        signature: [0u8; 65],
        preimage: None,
    }
}

fn preimage_unlock(unlock_type: u8, preimage: Hash256) -> Unlock {
    Unlock {
        unlock_type,
        with_preimage: true,
        signature: [0u8; 65],
        preimage: Some(preimage),
    }
}

fn ckb_output(capacity: u64, lock: Script) -> (CellOutput, Vec<u8>) {
    (
        CellOutput::new_builder()
            .capacity(capacity)
            .lock(lock)
            .build(),
        vec![],
    )
}

fn udt_output(
    capacity: u64,
    lock: Script,
    udt_type: Script,
    amount: u128,
) -> (CellOutput, Vec<u8>) {
    (
        CellOutput::new_builder()
            .capacity(capacity)
            .lock(lock)
            .type_(Some(udt_type).pack())
            .build(),
        amount.to_le_bytes().to_vec(),
    )
}

fn run_single_watched_tx(
    channel_id: &Hash256,
    outpoint: OutPoint,
    cell: WatchedCommitmentCell,
    tx: &Transaction,
) -> (
    Option<usize>,
    HashMap<OutPoint, WatchedCommitmentCell>,
    TestWatchtowerStore,
) {
    let mut watched_outpoints = HashMap::from([(outpoint, cell)]);
    let mut processed_tx_hashes = HashSet::new();
    let store = TestWatchtowerStore::default();
    let processed = process_watched_settlement_tx(
        tx,
        &mut watched_outpoints,
        &mut processed_tx_hashes,
        channel_id,
        &store,
        &NodeId::local(),
    );
    (processed, watched_outpoints, store)
}

fn tx_with_outputs(
    input_out_points: Vec<OutPoint>,
    outputs: Vec<(CellOutput, Vec<u8>)>,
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
    for (output, data) in outputs {
        tx_builder = tx_builder.output(output).output_data(data.pack());
    }
    for witness in witnesses {
        tx_builder = tx_builder.witness(witness.pack());
    }
    tx_builder.build().data()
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
    prefix: &Script,
    outpoint: OutPoint,
    payment_hashes: &[[u8; 32]],
    capacity: u64,
) -> HashMap<OutPoint, WatchedCommitmentCell> {
    let (sw, _) =
        build_settlement_witness_parts(payment_hashes, [6u8; 20], 2_000, [7u8; 20], 3_000, vec![]);
    let tracked = payment_hashes
        .iter()
        .enumerate()
        .map(|(index, payment_hash)| tracked_tlc(*payment_hash, index as u64))
        .collect();
    HashMap::from([(
        outpoint,
        watched_ckb_cell(prefix, &sw, capacity, tracked, 0),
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
    let mut watched_outpoints = watched_outpoints(
        &lock_prefix,
        OutPoint::new([7u8; 32].pack(), 0),
        &[[43u8; 32]],
        6_000,
    );
    let mut processed_tx_hashes = HashSet::new();
    let store = TestWatchtowerStore::default();
    let self_node_id = NodeId::local();

    let processed = process_watched_settlement_tx(
        &attacker_tx,
        &mut watched_outpoints,
        &mut processed_tx_hashes,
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
    let mut watched_outpoints = watched_outpoints(
        &lock_prefix,
        watched_out_point,
        &[malicious_payment_hash],
        6_000,
    );
    let mut processed_tx_hashes = HashSet::new();
    let store = TestWatchtowerStore::default();
    let self_node_id = NodeId::local();

    let processed = process_watched_settlement_tx(
        &tx,
        &mut watched_outpoints,
        &mut processed_tx_hashes,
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
    let (sw, witness) = build_settlement_witness_parts(
        &[payment_hash],
        [6u8; 20],
        2_000,
        [7u8; 20],
        3_000,
        vec![unlock(0)],
    );
    let tx = tx_with_outputs(
        vec![first_commitment_out_point.clone()],
        vec![ckb_output(5_000, next_commitment_lock(&lock_prefix, &sw))],
        vec![witness],
    );
    let tracked = tracked_tlc(payment_hash, 0);
    let (processed, watched_outpoints, store) = run_single_watched_tx(
        &channel_id,
        first_commitment_out_point,
        watched_ckb_cell(&lock_prefix, &sw, 6_000, vec![tracked.clone()], 0),
        &tx,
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
    let (sw, witness) = build_settlement_witness_parts(
        &[first_hash, second_hash],
        [6u8; 20],
        2_000,
        [7u8; 20],
        3_000,
        vec![unlock(1)],
    );
    let tx = tx_with_outputs(
        vec![first_commitment_out_point.clone()],
        vec![ckb_output(6_000, next_commitment_lock(&lock_prefix, &sw))],
        vec![witness],
    );
    let (processed, watched_outpoints, store) = run_single_watched_tx(
        &channel_id,
        first_commitment_out_point,
        watched_ckb_cell(&lock_prefix, &sw, 7_000, tracked.to_vec(), 0),
        &tx,
    );

    assert_eq!(processed, Some(0));
    let settlements = store.settlements();
    assert_eq!(settlements.len(), 1);
    assert_eq!(settlements[0].1, TLCId::Offered(1));
    assert_eq!(settlements[0].2.payment_hash, tracked[1].payment_hash);
    let remaining = watched_outpoints
        .get(&OutPoint::new(tx.calc_tx_hash(), 0))
        .expect("next settlement outpoint tracked");
    assert_eq!(remaining.tracked_tlcs, tracked[..1]);
}

#[test]
fn final_party_unlock_keeps_pending_tlcs_tracked() {
    let lock_prefix = commitment_lock_prefix();
    let channel_id: Hash256 = [9u8; 32].into();
    let payment_hashes = [[41u8; 32], [42u8; 32]];
    let first_commitment_out_point = OutPoint::new([7u8; 32].pack(), 0);
    let (sw, witness) = build_settlement_witness_parts(
        &payment_hashes,
        [6u8; 20],
        2_000,
        [7u8; 20],
        3_000,
        vec![unlock(0xFE)],
    );
    let tx = tx_with_outputs(
        vec![first_commitment_out_point.clone()],
        vec![ckb_output(5_000, next_commitment_lock(&lock_prefix, &sw))],
        vec![witness],
    );
    let tracked = [
        tracked_tlc(payment_hashes[0], 0),
        tracked_tlc(payment_hashes[1], 1),
    ];
    let (processed, watched_outpoints, store) = run_single_watched_tx(
        &channel_id,
        first_commitment_out_point,
        watched_ckb_cell(&lock_prefix, &sw, 7_000, tracked.to_vec(), 0),
        &tx,
    );

    assert_eq!(processed, Some(0));
    assert!(
        store.settlements().is_empty(),
        "a party-balance unlock is not a settlement proof for any pending TLC"
    );
    assert_eq!(
        watched_outpoints
            .get(&OutPoint::new(tx.calc_tx_hash(), 0))
            .map(|c| &c.tracked_tlcs),
        Some(&tracked.to_vec()),
        "the successor witness still contains every pending TLC"
    );
}

#[test]
fn terminal_final_party_unlock_records_settled_without_preimage() {
    // Issue #1611: after #1583 the watchtower skips every final-party unlock. When the
    // unlock consumes the last commitment cell (two_parties_all_settled), the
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
        let (remote_pk, remote_amt, local_pk, local_amt) = if unlock_type == 0xFE {
            ([6u8; 20], 2_000, [0u8; 20], 0)
        } else {
            ([0u8; 20], 0, [7u8; 20], 3_000)
        };
        let (sw, witness) = build_settlement_witness_parts(
            &payment_hashes,
            remote_pk,
            remote_amt,
            local_pk,
            local_amt,
            vec![unlock(unlock_type)],
        );
        let tx = tx_with_outputs(
            vec![first_commitment_out_point.clone()],
            vec![ckb_output(5_000, party_balance_lock.clone())],
            vec![witness],
        );
        let (processed, watched_outpoints, store) = run_single_watched_tx(
            &channel_id,
            first_commitment_out_point.clone(),
            watched_ckb_cell(&lock_prefix, &sw, 5_000, tracked.to_vec(), 1),
            &tx,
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
    // HTLC unlock (1) must precede party unlock (0xFE) per commitment-lock ordering rules.
    let (sw, witness) = build_settlement_witness_parts(
        &payment_hashes,
        [6u8; 20],
        2_000,
        [7u8; 20],
        3_000,
        vec![unlock(1), unlock(0xFE)],
    );
    let tx = tx_with_outputs(
        vec![first_commitment_out_point.clone()],
        vec![ckb_output(4_000, next_commitment_lock(&lock_prefix, &sw))],
        vec![witness],
    );
    let tracked = [
        tracked_tlc(payment_hashes[0], 0),
        tracked_tlc(payment_hashes[1], 1),
    ];
    let (processed, watched_outpoints, store) = run_single_watched_tx(
        &channel_id,
        first_commitment_out_point,
        watched_ckb_cell(&lock_prefix, &sw, 7_000, tracked.to_vec(), 0),
        &tx,
    );

    assert_eq!(processed, Some(0));
    let settlements = store.settlements();
    assert_eq!(settlements.len(), 1);
    assert_eq!(settlements[0].1, TLCId::Offered(1));
    assert_eq!(settlements[0].2.payment_hash, tracked[1].payment_hash);
    assert_eq!(
        watched_outpoints
            .get(&OutPoint::new(tx.calc_tx_hash(), 0))
            .map(|c| &c.tracked_tlcs),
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
    let (sw, witness) = build_settlement_witness_parts(
        &[payment_hash],
        [6u8; 20],
        2_000,
        [7u8; 20],
        3_000,
        vec![unlock(0)],
    );
    let tx = tx_with_outputs(
        vec![first_commitment_out_point.clone()],
        vec![
            ckb_output(5_000, next_commitment_lock(&lock_prefix, &sw)),
            ckb_output(1_000, settlement_lock(&lock_prefix)),
        ],
        vec![witness],
    );
    let extra_same_prefix_out_point = OutPoint::new(tx.calc_tx_hash(), 1);
    let mut watched_outpoints = watched_outpoints(
        &lock_prefix,
        first_commitment_out_point,
        &[payment_hash],
        6_000,
    );
    let mut processed_tx_hashes = HashSet::new();
    let store = TestWatchtowerStore::default();
    let self_node_id = NodeId::local();

    let processed = process_watched_settlement_tx(
        &tx,
        &mut watched_outpoints,
        &mut processed_tx_hashes,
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
    let (parent_sw, parent_witness) = build_settlement_witness_parts(
        &[parent_payment_hash, child_payment_hash],
        [6u8; 20],
        2_000,
        [7u8; 20],
        3_000,
        vec![unlock(0)],
    );
    let parent_tx = tx_with_outputs(
        vec![first_commitment_out_point.clone()],
        vec![ckb_output(
            6_000,
            next_commitment_lock(&lock_prefix, &parent_sw),
        )],
        vec![parent_witness],
    );
    let (child_sw, child_witness) = build_settlement_witness_parts(
        &[child_payment_hash],
        [6u8; 20],
        2_000,
        [7u8; 20],
        3_000,
        vec![unlock(0)],
    );
    let child_tx = tx_with_outputs(
        vec![OutPoint::new(parent_tx.calc_tx_hash(), 0)],
        vec![ckb_output(
            5_000,
            next_commitment_lock(&lock_prefix, &child_sw),
        )],
        vec![child_witness],
    );
    let mut watched_outpoints = watched_outpoints(
        &lock_prefix,
        first_commitment_out_point,
        &[parent_payment_hash, child_payment_hash],
        7_000,
    );
    let mut processed_tx_hashes = HashSet::new();
    let store = TestWatchtowerStore::default();
    let self_node_id = NodeId::local();

    assert_eq!(
        process_watched_settlement_tx(
            &parent_tx,
            &mut watched_outpoints,
            &mut processed_tx_hashes,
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
    let (parent_sw, parent_witness) = build_settlement_witness_parts(
        &[parent_payment_hash, child_payment_hash],
        [6u8; 20],
        2_000,
        [7u8; 20],
        3_000,
        vec![unlock(0)],
    );
    let parent_tx = tx_with_outputs(
        vec![first_commitment_out_point.clone()],
        vec![ckb_output(
            6_000,
            next_commitment_lock(&lock_prefix, &parent_sw),
        )],
        vec![parent_witness],
    );
    let (child_sw, child_witness) = build_settlement_witness_parts(
        &[child_payment_hash],
        [6u8; 20],
        2_000,
        [7u8; 20],
        3_000,
        vec![unlock(0)],
    );
    let child_tx = tx_with_outputs(
        vec![OutPoint::new(parent_tx.calc_tx_hash(), 0)],
        vec![ckb_output(
            5_000,
            next_commitment_lock(&lock_prefix, &child_sw),
        )],
        vec![child_witness],
    );
    let mut watched_outpoints = watched_outpoints(
        &lock_prefix,
        first_commitment_out_point,
        &[parent_payment_hash, child_payment_hash],
        7_000,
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

#[test]
fn terminal_two_parties_all_settled_with_spoofed_prefix_output_zero() {
    let lock_prefix = commitment_lock_prefix();
    let channel_id: Hash256 = [9u8; 32].into();
    let payment_hashes = [[41u8; 32], [42u8; 32]];
    let first_commitment_out_point = OutPoint::new([7u8; 32].pack(), 0);
    let tracked = [
        tracked_tlc(payment_hashes[0], 0),
        tracked_tlc(payment_hashes[1], 1),
    ];
    let (sw, witness) = build_settlement_witness_parts(
        &payment_hashes,
        [6u8; 20],
        2_000,
        [0u8; 20],
        0,
        vec![unlock(0xFE)],
    );

    // Test both a random-hash prefix lock AND an output[0] mimicking exact expected_lock_args.
    for spoofed_lock in [
        settlement_lock(&lock_prefix),
        next_commitment_lock(&lock_prefix, &sw),
    ] {
        let tx = tx_with_outputs(
            vec![first_commitment_out_point.clone()],
            vec![ckb_output(6_100_000_000, spoofed_lock)],
            vec![witness.clone()],
        );
        let (processed, watched_outpoints, store) = run_single_watched_tx(
            &channel_id,
            first_commitment_out_point.clone(),
            watched_ckb_cell(&lock_prefix, &sw, 10_000, tracked.to_vec(), 1),
            &tx,
        );

        assert_eq!(processed, Some(0));
        let settlements = store.settlements();
        assert_eq!(settlements.len(), 2);
        assert!(settlements.iter().all(|(_, _, s)| s.preimage.is_none()));
        assert!(
            watched_outpoints.is_empty(),
            "terminal sweep must never track spoofed output[0]"
        );
    }
}

#[test]
fn terminal_combined_htlc_preimage_and_final_party_unlock_with_spoofed_output_zero() {
    let lock_prefix = commitment_lock_prefix();
    let channel_id: Hash256 = [9u8; 32].into();
    let preimage: Hash256 = [77u8; 32].into();
    let fulfilled_hash: [u8; 32] = HashAlgorithm::CkbHash.hash(preimage);
    let remaining_hash = [42u8; 32];
    let payment_hashes = [fulfilled_hash, remaining_hash];
    let first_commitment_out_point = OutPoint::new([7u8; 32].pack(), 0);
    let tracked = [
        tracked_tlc(payment_hashes[0], 0),
        tracked_tlc(payment_hashes[1], 1),
    ];
    let (sw, witness) = build_settlement_witness_parts(
        &payment_hashes,
        [6u8; 20],
        2_000,
        [0u8; 20],
        0,
        vec![preimage_unlock(0, preimage), unlock(0xFE)],
    );
    let tx = tx_with_outputs(
        vec![first_commitment_out_point.clone()],
        vec![ckb_output(
            6_100_000_000,
            next_commitment_lock(&lock_prefix, &sw),
        )],
        vec![witness],
    );
    let (processed, watched_outpoints, store) = run_single_watched_tx(
        &channel_id,
        first_commitment_out_point,
        watched_ckb_cell(&lock_prefix, &sw, 10_000, tracked.to_vec(), 1),
        &tx,
    );

    assert_eq!(processed, Some(0));
    let settlements = store.settlements();
    assert_eq!(settlements.len(), 2);
    assert_eq!(settlements[0].1, TLCId::Offered(0));
    assert_eq!(settlements[0].2.preimage, Some(preimage));
    assert_eq!(settlements[1].1, TLCId::Offered(1));
    assert_eq!(settlements[1].2.preimage, None);
    assert_eq!(
        store.get_watch_preimage(&NodeId::local(), &tracked[0].payment_hash),
        Some(preimage)
    );
    assert!(watched_outpoints.is_empty());
}

#[test]
fn terminal_new_amount_zero_without_party_unlock_ckb_and_udt() {
    let lock_prefix = commitment_lock_prefix();
    let channel_id: Hash256 = [9u8; 32].into();
    let payment_hashes = [[41u8; 32], [42u8; 32]];
    let first_commitment_out_point = OutPoint::new([7u8; 32].pack(), 0);
    let tracked = [
        tracked_tlc(payment_hashes[0], 0),
        tracked_tlc(payment_hashes[1], 1),
    ];
    let (sw, witness) = build_settlement_witness_parts(
        &payment_hashes,
        [6u8; 20],
        0,
        [7u8; 20],
        0,
        vec![unlock(0)],
    );
    let party_lock = Script::new_builder().args([9u8; 8].to_vec().pack()).build();
    let udt_type = Script::new_builder()
        .code_hash(Byte32::from([8u8; 32]))
        .hash_type(ScriptHashType::Type)
        .args([5u8; 32].to_vec().pack())
        .build();

    // CKB: input capacity == 1_000 (HTLC 0 payment_amount) -> new_amount == 0, with and without spoofed output[0]
    for output_lock in [party_lock.clone(), next_commitment_lock(&lock_prefix, &sw)] {
        let tx = tx_with_outputs(
            vec![first_commitment_out_point.clone()],
            vec![ckb_output(6_100_000_000, output_lock)],
            vec![witness.clone()],
        );
        let (processed, watched_outpoints, store) = run_single_watched_tx(
            &channel_id,
            first_commitment_out_point.clone(),
            watched_ckb_cell(&lock_prefix, &sw, 1_000, tracked.to_vec(), 0),
            &tx,
        );
        assert_eq!(processed, Some(0));
        let settlements = store.settlements();
        assert_eq!(settlements.len(), 2);
        assert_eq!(settlements[0].1, TLCId::Offered(0));
        assert_eq!(settlements[1].1, TLCId::Offered(1));
        assert!(settlements.iter().all(|(_, _, s)| s.preimage.is_none()));
        assert!(watched_outpoints.is_empty());
    }

    // UDT: input UDT amount == 1_000 (HTLC 0 payment_amount) -> new_amount == 0, with no successor
    // and with a spoofed prefix-matching output[0] (wrong witness hash) -> Terminal.
    for output_lock in [party_lock, settlement_lock(&lock_prefix)] {
        let tx = tx_with_outputs(
            vec![first_commitment_out_point.clone()],
            vec![udt_output(14_200_000_000, output_lock, udt_type.clone(), 0)],
            vec![witness.clone()],
        );
        let (processed, watched_outpoints, store) = run_single_watched_tx(
            &channel_id,
            first_commitment_out_point.clone(),
            watched_udt_cell(
                &lock_prefix,
                &sw,
                14_200_000_000,
                udt_type.clone(),
                1_000,
                tracked.to_vec(),
                0,
            ),
            &tx,
        );
        assert_eq!(processed, Some(0));
        let settlements = store.settlements();
        assert_eq!(settlements.len(), 2);
        assert_eq!(settlements[0].1, TLCId::Offered(0));
        assert_eq!(settlements[1].1, TLCId::Offered(1));
        assert!(settlements.iter().all(|(_, _, s)| s.preimage.is_none()));
        assert!(watched_outpoints.is_empty());
    }
}

#[test]
fn terminal_new_amount_zero_single_party_unlock_with_nonzero_other_party_pubkey() {
    let lock_prefix = commitment_lock_prefix();
    let channel_id: Hash256 = [9u8; 32].into();
    let payment_hashes = [[41u8; 32]];
    let first_commitment_out_point = OutPoint::new([7u8; 32].pack(), 0);
    let tracked = [tracked_tlc(payment_hashes[0], 0)];
    // Local pubkey hash is non-zero (`two_parties_all_settled == false`), but remote unlock
    // drains `new_amount` to 0 (`2_000.saturating_sub(2_000) == 0`).
    let (sw, witness) = build_settlement_witness_parts(
        &payment_hashes,
        [6u8; 20],
        2_000,
        [7u8; 20],
        0,
        vec![unlock(0xFE)],
    );
    let tx = tx_with_outputs(
        vec![first_commitment_out_point.clone()],
        vec![ckb_output(
            6_100_000_000,
            next_commitment_lock(&lock_prefix, &sw),
        )],
        vec![witness],
    );
    let (processed, watched_outpoints, store) = run_single_watched_tx(
        &channel_id,
        first_commitment_out_point,
        watched_ckb_cell(&lock_prefix, &sw, 2_000, tracked.to_vec(), 0),
        &tx,
    );

    assert_eq!(processed, Some(0));
    let settlements = store.settlements();
    assert_eq!(settlements.len(), 1);
    assert_eq!(settlements[0].1, TLCId::Offered(0));
    assert_eq!(settlements[0].2.preimage, None);
    assert!(watched_outpoints.is_empty());
}

#[test]
fn non_terminal_successor_validation_rejects_mismatched_hash_flag_type_capacity_udt() {
    let lock_prefix = commitment_lock_prefix();
    let payment_hashes = [[41u8; 32], [42u8; 32]];
    let first_outpoint = OutPoint::new([7u8; 32].pack(), 0);
    let (sw, witness) = build_settlement_witness_parts(
        &payment_hashes,
        [6u8; 20],
        2_000,
        [7u8; 20],
        3_000,
        vec![unlock(0)],
    );
    let expected_lock = next_commitment_lock(&lock_prefix, &sw);
    let input_lock = commitment_lock_with_witness(&lock_prefix, &sw.to_witness(), 0);
    let ckb_input = ckb_output(7_000, input_lock.clone()).0;
    let udt_type = Script::new_builder()
        .code_hash(Byte32::from([8u8; 32]))
        .hash_type(ScriptHashType::Type)
        .args([5u8; 32].to_vec().pack())
        .build();
    let other_type = Script::new_builder()
        .code_hash(Byte32::from([9u8; 32]))
        .hash_type(ScriptHashType::Type)
        .args([5u8; 32].to_vec().pack())
        .build();

    let classify_out = |input: &CellOutput,
                        in_data: &[u8],
                        out_cap: u64,
                        out_lock: Script,
                        out_type: Option<Script>,
                        out_data: Vec<u8>,
                        w: Vec<u8>| {
        let output = CellOutput::new_builder()
            .capacity(out_cap)
            .lock(out_lock)
            .type_(out_type.pack())
            .build();
        let tx = tx_with_outputs(
            vec![first_outpoint.clone()],
            vec![(output, out_data)],
            vec![w],
        );
        classify_settlement_transition(input, in_data, &tx, 0)
    };

    // 1. Mismatched args[36..56] hash
    assert!(matches!(
        classify_out(
            &ckb_input,
            &[],
            6_000,
            settlement_lock(&lock_prefix),
            None,
            vec![],
            witness.clone()
        ),
        SettlementTransition::Invalid(_)
    ));

    // 2. args[56] == 0x00 instead of 0x01
    let mut bad_flag_args = expected_lock.args().raw_data().to_vec();
    bad_flag_args[56] = 0x00;
    let bad_flag_lock = expected_lock
        .clone()
        .as_builder()
        .args(bad_flag_args.pack())
        .build();
    assert!(matches!(
        classify_out(
            &ckb_input,
            &[],
            6_000,
            bad_flag_lock,
            None,
            vec![],
            witness.clone()
        ),
        SettlementTransition::Invalid(_)
    ));

    // 3. CKB output with a type script is accepted by deployed commitment-lock binaries
    // that only check capacity equality on CKB successors; watchtower must still track it.
    assert!(matches!(
        classify_out(
            &ckb_input,
            &[],
            6_000,
            expected_lock.clone(),
            Some(udt_type.clone()),
            vec![],
            witness.clone()
        ),
        SettlementTransition::Successor { .. }
    ));

    // 4. CKB output with wrong capacity
    assert!(matches!(
        classify_out(
            &ckb_input,
            &[],
            5_999,
            expected_lock.clone(),
            None,
            vec![],
            witness.clone()
        ),
        SettlementTransition::Invalid(_)
    ));

    // 5. UDT input checks: wrong type, wrong amount, wrong capacity when !is_party_settlement
    let (udt_input, udt_input_data) =
        udt_output(14_200_000_000, input_lock, udt_type.clone(), 7_000);
    assert!(matches!(
        classify_out(
            &udt_input,
            &udt_input_data,
            14_200_000_000,
            expected_lock.clone(),
            Some(other_type),
            6_000u128.to_le_bytes().to_vec(),
            witness.clone()
        ),
        SettlementTransition::Invalid(_)
    ));
    assert!(matches!(
        classify_out(
            &udt_input,
            &udt_input_data,
            14_200_000_000,
            expected_lock.clone(),
            Some(udt_type.clone()),
            5_999u128.to_le_bytes().to_vec(),
            witness.clone()
        ),
        SettlementTransition::Invalid(_)
    ));
    assert!(matches!(
        classify_out(
            &udt_input,
            &udt_input_data,
            14_199_999_999,
            expected_lock.clone(),
            Some(udt_type.clone()),
            6_000u128.to_le_bytes().to_vec(),
            witness
        ),
        SettlementTransition::Invalid(_)
    ));

    // 6. UDT capacity IS allowed to change when is_party_settlement == true
    let (party_sw, party_witness) = build_settlement_witness_parts(
        &payment_hashes,
        [6u8; 20],
        2_000,
        [7u8; 20],
        3_000,
        vec![unlock(0xFE)],
    );
    assert!(matches!(
        classify_out(
            &udt_input,
            &udt_input_data,
            14_000_000_000,
            next_commitment_lock(&lock_prefix, &party_sw),
            Some(udt_type),
            5_000u128.to_le_bytes().to_vec(),
            party_witness
        ),
        SettlementTransition::Successor { .. }
    ));

    // 7. Revocation witness (witness[16] == 0x00) is classified as Revocation when complete,
    //    and Invalid when truncated below REVOCATION_WITNESS_LEN.
    let rev_witness = [XUDT_COMPATIBLE_WITNESS.as_slice(), &[0x00], &[0xAA; 104]].concat();
    assert!(matches!(
        classify_out(
            &ckb_input,
            &[],
            6_000,
            expected_lock.clone(),
            None,
            vec![],
            rev_witness
        ),
        SettlementTransition::Revocation
    ));
    let short_rev_witness = [XUDT_COMPATIBLE_WITNESS.as_slice(), &[0x00], &[0xAA; 80]].concat();
    assert!(matches!(
        classify_out(
            &ckb_input,
            &[],
            6_000,
            expected_lock.clone(),
            None,
            vec![],
            short_rev_witness
        ),
        SettlementTransition::Invalid(_)
    ));

    // 8. Duplicate HTLC unlocks rejected without underflow in SettlementWitness::update()
    let (mut dup_sw, dup_witness) = build_settlement_witness_parts(
        &payment_hashes,
        [6u8; 20],
        2_000,
        [7u8; 20],
        3_000,
        vec![unlock(0), unlock(0)],
    );
    assert!(!dup_sw.update());
    assert!(matches!(
        classify_out(
            &ckb_input,
            &[],
            5_000,
            expected_lock,
            None,
            vec![],
            dup_witness
        ),
        SettlementTransition::Invalid(_)
    ));
}

#[test]
fn non_zero_unlock_count_byte_need_not_match_unlocks_len() {
    let lock_prefix = commitment_lock_prefix();
    let channel_id: Hash256 = [9u8; 32].into();
    let payment_hashes = [[41u8; 32], [42u8; 32]];
    let first_outpoint = OutPoint::new([7u8; 32].pack(), 0);
    let tracked = [
        tracked_tlc(payment_hashes[0], 0),
        tracked_tlc(payment_hashes[1], 1),
    ];

    // (a) witness[16] = 0x02 with 1 unlock: commitment-lock accepts any non-zero byte.
    let (sw_one, mut witness_one) = build_settlement_witness_parts(
        &payment_hashes,
        [6u8; 20],
        2_000,
        [7u8; 20],
        3_000,
        vec![unlock(0)],
    );
    witness_one[16] = 0x02;
    let tx_one = tx_with_outputs(
        vec![first_outpoint.clone()],
        vec![ckb_output(
            6_000,
            next_commitment_lock(&lock_prefix, &sw_one),
        )],
        vec![witness_one.clone()],
    );
    let (processed, watched_outpoints, store) = run_single_watched_tx(
        &channel_id,
        first_outpoint.clone(),
        watched_ckb_cell(&lock_prefix, &sw_one, 7_000, tracked.to_vec(), 0),
        &tx_one,
    );
    assert_eq!(processed, Some(0));
    assert_eq!(store.settlements().len(), 1);
    assert!(watched_outpoints.contains_key(&OutPoint::new(tx_one.calc_tx_hash(), 0)));

    // (b) witness[16] = 0x01 with 2 unlocks (HTLC + final party unlock -> Terminal).
    let (sw_two, mut witness_two) = build_settlement_witness_parts(
        &payment_hashes,
        [6u8; 20],
        2_000,
        [0u8; 20],
        0,
        vec![unlock(0), unlock(0xFE)],
    );
    witness_two[16] = 0x01;
    let tx_two = tx_with_outputs(
        vec![first_outpoint.clone()],
        vec![ckb_output(
            6_100_000_000,
            next_commitment_lock(&lock_prefix, &sw_two),
        )],
        vec![witness_two],
    );
    let (processed, watched_outpoints, store) = run_single_watched_tx(
        &channel_id,
        first_outpoint.clone(),
        watched_ckb_cell(&lock_prefix, &sw_two, 10_000, tracked.to_vec(), 1),
        &tx_two,
    );
    assert_eq!(processed, Some(0));
    assert_eq!(store.settlements().len(), 2);
    assert!(watched_outpoints.is_empty());

    // (c) Non-boolean with_preimage flag (0x02) in unlock is rejected.
    let mut bad_preimage_flag_witness = witness_one;
    let unlock_start = 16 + 1 + sw_one.to_witness().len();
    bad_preimage_flag_witness[unlock_start + 1] = 0x02;
    let tx_bad_flag = tx_with_outputs(
        vec![first_outpoint],
        vec![ckb_output(
            6_000,
            next_commitment_lock(&lock_prefix, &sw_one),
        )],
        vec![bad_preimage_flag_witness],
    );
    let input_cell = ckb_output(
        7_000,
        commitment_lock_with_witness(&lock_prefix, &sw_one.to_witness(), 0),
    )
    .0;
    assert!(matches!(
        classify_settlement_transition(&input_cell, &[], &tx_bad_flag, 0),
        SettlementTransition::Invalid(_)
    ));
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

#[test]
fn udt_zero_remaining_amount_with_valid_successor_tracks_reserved_ckb_cell() {
    // Reproduces a one-sided UDT channel where remote settles all 1,000 UDT (`new_amount == 0`)
    // via 0xFE while local still has non-zero pubkey_hash (`!two_parties_all_settled`) and
    // reserved CKB capacity left in a valid successor `output[0]` carrying 0 UDT.
    let prefix = commitment_lock_prefix();
    let channel_id = Hash256::from([0xE0u8; 32]);
    let udt_type = Script::new_builder()
        .code_hash([0xAAu8; 32].pack())
        .args([0xBBu8; 32])
        .build();
    let first_outpoint = OutPoint::new(Byte32::from([0xE1u8; 32]), 0);
    let (sw0, witness) =
        build_settlement_witness_parts(&[], [0x11; 20], 1_000, [0x22; 20], 0, vec![unlock(0xFE)]);
    let input_cell = watched_udt_cell(&prefix, &sw0, 30_000, udt_type.clone(), 1_000, vec![], 0x00);
    let next_lock = next_commitment_lock(&prefix, &sw0);

    // 1. Valid UDT successor `output[0]` carrying 0 UDT and local's reserved CKB -> Successor
    //    (must be tracked in `watched_outpoints` so local's watchtower can recover its CKB).
    let valid_successor_tx = tx_with_outputs(
        vec![first_outpoint.clone()],
        vec![udt_output(18_000, next_lock, udt_type.clone(), 0)],
        vec![witness.clone()],
    );
    assert!(matches!(
        classify_settlement_transition(
            &input_cell.output,
            input_cell.output_data.raw_data().as_ref(),
            &valid_successor_tx,
            0,
        ),
        SettlementTransition::Successor { .. }
    ));
    let (processed, watched, _store) = run_single_watched_tx(
        &channel_id,
        first_outpoint.clone(),
        input_cell.clone(),
        &valid_successor_tx,
    );
    assert_eq!(processed, Some(0));
    assert!(
        watched.contains_key(&OutPoint::new(valid_successor_tx.calc_tx_hash(), 0)),
        "valid 0-UDT successor carrying unsettled party's reserved CKB must stay tracked"
    );

    // 2. Spoofed `output[0]` (wrong hash) at `new_amount == 0` -> Terminal (not tracked).
    let spoofed_lock = commitment_lock_with_witness(&prefix, &[0xFF; 73], 0x01);
    let spoofed_tx = tx_with_outputs(
        vec![first_outpoint.clone()],
        vec![udt_output(18_000, spoofed_lock, udt_type, 0)],
        vec![witness],
    );
    assert!(matches!(
        classify_settlement_transition(
            &input_cell.output,
            input_cell.output_data.raw_data().as_ref(),
            &spoofed_tx,
            0,
        ),
        SettlementTransition::Terminal { .. }
    ));
    let (processed, watched, _store) =
        run_single_watched_tx(&channel_id, first_outpoint, input_cell, &spoofed_tx);
    assert_eq!(processed, Some(0));
    assert!(watched.is_empty());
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

fn combined_terminal_tx(htlcs: &[Htlc], unlocks: &[Unlock]) -> TransactionView {
    let mut witness = XUDT_COMPATIBLE_WITNESS.to_vec();
    witness.push(unlocks.len() as u8);
    let sw = SettlementWitness {
        pending_htlc_count: htlcs.len(),
        pending_htlcs: htlcs.to_vec(),
        settlement_remote_pubkey_hash: [0u8; 20],
        settlement_remote_amount: 0,
        settlement_local_pubkey_hash: [6u8; 20],
        settlement_local_amount: 50_000,
        unlocks: Vec::new(),
    };
    witness.extend_from_slice(&sw.to_witness());
    for unlock in unlocks {
        witness.extend_from_slice(&unlock.to_witness());
    }
    TransactionBuilder::default()
        .witness(witness.pack())
        .build()
}

#[test]
fn test_wt02_reconcile_combined_terminal_witness_balance_before_htlc() {
    let store = TestWatchtowerStore::default();
    let preimage = Hash256::from([0x77; 32]);
    let payment_hash: [u8; 32] = HashAlgorithm::CkbHash.hash(preimage);
    let htlc = test_htlc(payment_hash);
    let tracked = vec![tracked_tlc(payment_hash, 10)];

    let tx = combined_terminal_tx(
        &[htlc],
        &[
            Unlock {
                unlock_type: 0xFF,
                with_preimage: false,
                signature: [0u8; 65],
                preimage: None,
            },
            Unlock {
                unlock_type: 0,
                with_preimage: true,
                signature: [0u8; 65],
                preimage: Some(preimage),
            },
        ],
    );

    let channel_id = Hash256::from([9u8; 32]);
    let raw_witness = tx.witnesses().get(0).unwrap().raw_data();
    let sw = SettlementWitness::build_from_witness(&raw_witness[XUDT_COMPATIBLE_WITNESS.len()..])
        .expect("valid settlement witness");
    let remaining = reconcile_settlement_witness(
        &tx.data(),
        &sw,
        &channel_id,
        &store,
        &NodeId::local(),
        &tracked,
        true,
    )
    .expect("reconcile combined terminal witness");
    assert!(remaining.is_empty());

    let settlements = store.settlements.lock().expect("lock").clone();
    assert_eq!(
        settlements.len(),
        1,
        "must record exactly one settlement entry for HTLC 0"
    );
    assert_eq!(
        settlements[0].2.preimage,
        Some(preimage),
        "WT-02 Order A: final balance unlock before HTLC unlock must not drop preimage"
    );
    assert_eq!(
        store.get_watch_preimage(&NodeId::local(), &payment_hash.into()),
        Some(preimage),
        "WT-02 Order A: watch_preimage must be persisted"
    );
}

#[test]
fn test_wt02_reconcile_combined_terminal_witness_htlc_before_balance() {
    let store = TestWatchtowerStore::default();
    let preimage_0 = Hash256::from([0x88; 32]);
    let payment_hash_0: [u8; 32] = HashAlgorithm::CkbHash.hash(preimage_0);
    let payment_hash_1 = [0x99; 32];
    let htlc_0 = test_htlc(payment_hash_0);
    let htlc_1 = test_htlc(payment_hash_1);
    let tracked = vec![
        tracked_tlc(payment_hash_0, 20),
        tracked_tlc(payment_hash_1, 21),
    ];

    let tx = combined_terminal_tx(
        &[htlc_0, htlc_1],
        &[
            Unlock {
                unlock_type: 0,
                with_preimage: true,
                signature: [0u8; 65],
                preimage: Some(preimage_0),
            },
            Unlock {
                unlock_type: 0xFF,
                with_preimage: false,
                signature: [0u8; 65],
                preimage: None,
            },
        ],
    );

    let channel_id = Hash256::from([10u8; 32]);
    let raw_witness = tx.witnesses().get(0).unwrap().raw_data();
    let sw = SettlementWitness::build_from_witness(&raw_witness[XUDT_COMPATIBLE_WITNESS.len()..])
        .expect("valid settlement witness");
    let remaining = reconcile_settlement_witness(
        &tx.data(),
        &sw,
        &channel_id,
        &store,
        &NodeId::local(),
        &tracked,
        true,
    )
    .expect("reconcile combined terminal witness");
    assert!(remaining.is_empty());

    let settlements = store.settlements.lock().expect("lock").clone();
    let tlc0_writes: Vec<_> = settlements
        .iter()
        .filter(|(_, id, _)| *id == TLCId::Offered(20))
        .collect();
    assert_eq!(
        tlc0_writes.len(),
        1,
        "WT-02 Order B: terminal balance unlock must not overwrite HTLC 0 with preimage=None"
    );
    assert_eq!(tlc0_writes[0].2.preimage, Some(preimage_0));

    let tlc1_writes: Vec<_> = settlements
        .iter()
        .filter(|(_, id, _)| *id == TLCId::Offered(21))
        .collect();
    assert_eq!(tlc1_writes.len(), 1);
    assert_eq!(
        tlc1_writes[0].2.preimage, None,
        "unclaimed HTLC 1 in terminal sweep must still be recorded with preimage=None"
    );
}
#[test]
fn test_build_settlement_tx_prioritizes_preimage_over_timeout_for_local_signer() {
    use crate::fiber::onchain_tlc_reconcile::tracked_settlement_tlcs;
    use crate::fiber::types::HashAlgorithm;
    use fiber_types::SettlementTlc;

    let local_settlement_key = Privkey::from(&[11u8; 32]);
    let remote_settlement_key = Privkey::from(&[12u8; 32]).pubkey();
    let preimage_later = Hash256::from([0x21u8; 32]);
    let hash_later: Hash256 = HashAlgorithm::CkbHash.hash(preimage_later).into();
    let preimage_earlier = Hash256::from([0x22u8; 32]);
    let hash_earlier: Hash256 = HashAlgorithm::CkbHash.hash(preimage_earlier).into();
    let timeout_hash = Hash256::from([0x23u8; 32]);

    // Index 0: expired offered TLC (timeout claimable by us when for_remote=false -> TLCId::Received
    // in local settlement_data corresponds to our offered TLC because for_remote=false flips TLCId).
    // Index 1: received TLC with known preimage, later expiry (2000).
    // Index 2: received TLC with known preimage, earlier expiry (1500) -> MUST win!
    let settlement_data = SettlementData {
        local_amount: 50_000_000_000,
        remote_amount: 50_000_000_000,
        tlcs: vec![
            SettlementTlc {
                tlc_id: TLCId::Received(0),
                payment_amount: 10_000_000_000,
                payment_hash: timeout_hash,
                hash_algorithm: HashAlgorithm::CkbHash,
                expiry: 1_000,
                local_key: Some(local_settlement_key.clone()),
                local_key_pubkey: None,
                local_key_commitment_number: None,
                remote_key: remote_settlement_key,
            },
            SettlementTlc {
                tlc_id: TLCId::Offered(1),
                payment_amount: 20_000_000_000,
                payment_hash: hash_later,
                hash_algorithm: HashAlgorithm::CkbHash,
                expiry: 2_000,
                local_key: Some(local_settlement_key.clone()),
                local_key_pubkey: None,
                local_key_commitment_number: None,
                remote_key: remote_settlement_key,
            },
            SettlementTlc {
                tlc_id: TLCId::Offered(2),
                payment_amount: 5_000_000_000,
                payment_hash: hash_earlier,
                hash_algorithm: HashAlgorithm::CkbHash,
                expiry: 1_500,
                local_key: Some(local_settlement_key.clone()),
                local_key_pubkey: None,
                local_key_commitment_number: None,
                remote_key: remote_settlement_key,
            },
        ],
    };

    let channel_data = ChannelData {
        channel_id: Hash256::from([19u8; 32]),
        funding_udt_type_script: None,
        local_settlement_key: Some(local_settlement_key),
        local_settlement_key_pubkey: None,
        remote_settlement_key,
        local_funding_pubkey: Privkey::from(&[13u8; 32]).pubkey(),
        remote_funding_pubkey: Privkey::from(&[14u8; 32]).pubkey(),
        remote_settlement_data: settlement_data.clone(),
        pending_remote_settlement_data: settlement_data.clone(),
        local_settlement_data: settlement_data.clone(),
        revocation_data: None,
        channel_features: ChannelFeatures::V2,
    };
    let witness = settlement_data_to_witness(
        &settlement_data,
        false,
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
        ckb_hash::blake2b_256(channel_data_x_only_aggregated_pubkey(&channel_data, true))[..20]
            .to_vec();
    args.extend_from_slice(&since.to_le_bytes());
    args.extend_from_slice(&1u64.to_be_bytes());
    args.extend_from_slice(&blake160(&witness).0);
    args.push(0);
    args.push(ChannelFeatures::V2.bits());
    let commitment_lock = get_script_by_contract(Contract::CommitmentLock, &args);
    let commitment_cell = Cell {
        output: CellOutput::new_builder()
            .capacity(200_000_000_000u64)
            .lock(commitment_lock)
            .build()
            .into(),
        output_data: Some(ckb_jsonrpc_types::JsonBytes::from_vec(vec![])),
        out_point: OutPoint::new(Byte32::from([18u8; 32]), 0).into(),
        block_number: 1u64.into(),
        tx_index: 1u32.into(),
    };

    let signer = LocalSigner::new(SecretKey::from_slice(&[17u8; 32]).unwrap());
    let mut collector = SettlementFeeCollector(ckb_sdk::traits::LiveCell {
        output: CellOutput::new_builder()
            .capacity(200_000_000_000u64)
            .lock(get_script_by_contract(
                Contract::Secp256k1Lock,
                signer.pubkey_hash(),
            ))
            .build(),
        output_data: Default::default(),
        out_point: OutPoint::new(Byte32::from([17u8; 32]), 0),
        block_number: 1,
        tx_index: 1,
    });
    let store = TestWatchtowerStore::default();
    store
        .channels
        .lock()
        .unwrap()
        .push((NodeId::local(), channel_data.clone()));
    store.insert_watch_preimage(NodeId::local(), hash_later, preimage_later);
    store.insert_watch_preimage(NodeId::local(), hash_earlier, preimage_earlier);
    let tracked = tracked_settlement_tlcs(&settlement_data, false, ChannelFeatures::V2);

    let tx = build_settlement_tx(
        &Default::default(),
        commitment_cell,
        EpochNumberWithFraction::new(10, 0, 1),
        EpochNumberWithFraction::new(13, 0, 1),
        3_000, // all TLCs expired, so index 0 timeout AND index 1/2 preimages are all eligible
        &NodeId::local(),
        false,
        channel_data,
        &settlement_data,
        None,
        &tracked,
        &signer,
        &mut collector,
        &store,
    )
    .expect("build settlement")
    .expect("eligible preimage TLC must produce a settlement tx");

    let raw_witness = tx.witnesses().get(0).unwrap().raw_data();
    let parsed =
        SettlementWitness::build_from_witness(&raw_witness[XUDT_COMPATIBLE_WITNESS.len()..])
            .expect("valid settlement witness");
    assert_eq!(parsed.unlocks.len(), 1);
    assert_eq!(
        parsed.unlocks[0].unlock_type, 2,
        "local signer must prioritize earliest-expiry preimage claim (index 2) over timeout (index 0) and later-expiry preimage (index 1)"
    );
    assert!(parsed.unlocks[0].with_preimage);
    assert_eq!(parsed.unlocks[0].preimage, Some(preimage_earlier));
}

#[tokio::test]
async fn reconcile_watchtower_held_cells_releases_reorged_tx_but_keeps_active_ones() {
    use std::collections::HashMap;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };

    use ckb_sdk::traits::{CellCollector, CellCollectorError, CellQueryOptions, LiveCell};

    #[derive(Clone, Default)]
    struct RecordingCollector(Vec<OutPoint>);

    #[async_trait::async_trait]
    impl CellCollector for RecordingCollector {
        async fn collect_live_cells_async(
            &mut self,
            _query: &CellQueryOptions,
            _apply_changes: bool,
        ) -> Result<(Vec<LiveCell>, u64), CellCollectorError> {
            Ok((vec![], 0))
        }

        fn lock_cell(&mut self, out_point: OutPoint, _: u64) -> Result<(), CellCollectorError> {
            self.0.push(out_point);
            Ok(())
        }

        fn apply_tx(&mut self, _: Transaction, _: u64) -> Result<(), CellCollectorError> {
            Ok(())
        }

        fn reset(&mut self) {}
    }

    let _serial = crate::ckb::held_cells::TEST_SERIAL.lock().await;
    let now_ms = 10_000u64;
    let tx_reorged_unknown = Hash256::from([0xa1; 32]);
    let tx_reorged_none = Hash256::from([0xa2; 32]);
    let tx_pending = Hash256::from([0xa3; 32]);
    let tx_committed = Hash256::from([0xa4; 32]);
    let tx_rpc_err = Hash256::from([0xa5; 32]);

    let c_unknown = OutPoint::new([0xb1; 32].pack(), 0);
    let c_none = OutPoint::new([0xb2; 32].pack(), 0);
    let c_pending = OutPoint::new([0xb3; 32].pack(), 0);
    let c_committed = OutPoint::new([0xb4; 32].pack(), 0);
    let c_err = OutPoint::new([0xb5; 32].pack(), 0);

    crate::ckb::held_cells::hold_for_watchtower_tx(tx_reorged_unknown, [c_unknown.clone()], now_ms);
    crate::ckb::held_cells::hold_for_watchtower_tx(tx_reorged_none, [c_none.clone()], now_ms);
    crate::ckb::held_cells::hold_for_watchtower_tx(tx_pending, [c_pending.clone()], now_ms);
    crate::ckb::held_cells::hold_for_watchtower_tx(tx_committed, [c_committed.clone()], now_ms);
    crate::ckb::held_cells::hold_for_watchtower_tx(tx_rpc_err, [c_err.clone()], now_ms);

    let statuses: HashMap<String, Option<&'static str>> = HashMap::from([
        (format!("{tx_reorged_unknown:#x}"), Some("unknown")),
        (format!("{tx_reorged_none:#x}"), None),
        (format!("{tx_pending:#x}"), Some("pending")),
        (format!("{tx_committed:#x}"), Some("committed")),
    ]);
    let err_hash = format!("{tx_rpc_err:#x}");

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind local rpc stub");
    let addr = listener.local_addr().expect("local addr");
    listener.set_nonblocking(true).expect("set nonblocking");
    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop);
    let server = std::thread::spawn(move || {
        while !stop_flag.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let mut buf = vec![0u8; 8192];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req_str = String::from_utf8_lossy(&buf[..n]);
                    let body = req_str.split("\r\n\r\n").nth(1).unwrap_or("{}");
                    let parsed: serde_json::Value =
                        serde_json::from_str(body).unwrap_or(serde_json::Value::Null);
                    let id = parsed.get("id").cloned().unwrap_or(serde_json::json!(1));
                    let tx_hash = parsed
                        .get("params")
                        .and_then(|p| p.get(0))
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let resp_body = if tx_hash == err_hash {
                        serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": { "code": -32000, "message": "transient rpc timeout" }
                        })
                        .to_string()
                    } else if let Some(Some(status)) = statuses.get(tx_hash) {
                        serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "transaction": null,
                                "tx_status": {
                                    "status": status,
                                    "block_hash": null,
                                    "block_number": null,
                                    "tx_index": null,
                                    "reason": null
                                },
                                "cycles": null,
                                "time_added_to_pool": null,
                                "fee": null,
                                "min_replace_fee": null
                            }
                        })
                        .to_string()
                    } else {
                        serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": null
                        })
                        .to_string()
                    };
                    let http_resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        resp_body.len(),
                        resp_body
                    );
                    let _ = stream.write_all(http_resp.as_bytes());
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    let ckb_client = CkbRpcClient::new(&format!("http://{addr}"));
    reconcile_watchtower_held_cells(&ckb_client, now_ms);

    stop.store(true, Ordering::Relaxed);
    let _ = server.join();

    let mut collector = RecordingCollector::default();
    crate::ckb::held_cells::lock_held(&mut collector, now_ms).unwrap();

    assert!(
        !collector.0.contains(&c_unknown),
        "Unknown/reorged tx fee cell must be released immediately"
    );
    assert!(
        !collector.0.contains(&c_none),
        "Missing/evicted tx fee cell must be released immediately"
    );
    assert!(
        collector.0.contains(&c_pending),
        "Pending tx fee cell must remain held"
    );
    assert!(
        collector.0.contains(&c_committed),
        "Committed tx fee cell must remain held"
    );
    assert!(
        collector.0.contains(&c_err),
        "Transient RPC error must preserve hold conservatively"
    );

    crate::ckb::held_cells::release_for_watchtower_tx(tx_pending);
    crate::ckb::held_cells::release_for_watchtower_tx(tx_committed);
    crate::ckb::held_cells::release_for_watchtower_tx(tx_rpc_err);
}

#[test]
fn test_build_settlement_tx_terminal_sweep_when_other_settled_and_only_expired_counterparty_htlcs_remain(
) {
    use crate::ckb::settlement::{classify_settlement_transition, SettlementTransition};
    use crate::fiber::onchain_tlc_reconcile::tracked_settlement_tlcs;
    use crate::fiber::types::HashAlgorithm;
    use fiber_types::SettlementTlc;

    let local_settlement_key = Privkey::from(&[21u8; 32]);
    let remote_settlement_key = Privkey::from(&[22u8; 32]).pubkey();
    let payment_hash = Hash256::from([0x31u8; 32]);

    // Counterparty-offered HTLC (Received from our perspective when for_remote=true):
    // expired, no preimage known, amount 50 CKB (< 99 CKB CommitmentLock occupied capacity).
    let settlement_data = SettlementData {
        local_amount: 100_000_000_000,
        remote_amount: 50_000_000_000,
        tlcs: vec![SettlementTlc {
            tlc_id: TLCId::Received(0),
            payment_amount: 5_000_000_000,
            payment_hash,
            hash_algorithm: HashAlgorithm::CkbHash,
            expiry: 1_000,
            local_key: Some(local_settlement_key.clone()),
            local_key_pubkey: None,
            local_key_commitment_number: None,
            remote_key: remote_settlement_key,
        }],
    };
    let channel_data = ChannelData {
        channel_id: Hash256::from([29u8; 32]),
        funding_udt_type_script: None,
        local_settlement_key: Some(local_settlement_key),
        local_settlement_key_pubkey: None,
        remote_settlement_key,
        local_funding_pubkey: Privkey::from(&[23u8; 32]).pubkey(),
        remote_funding_pubkey: Privkey::from(&[24u8; 32]).pubkey(),
        remote_settlement_data: settlement_data.clone(),
        pending_remote_settlement_data: settlement_data.clone(),
        local_settlement_data: settlement_data.clone(),
        revocation_data: None,
        channel_features: ChannelFeatures::V2,
    };

    // Previous settlement tx was remote settling their own balance (unlock_type 0xFE),
    // leaving remote slot zeroed ([0; 20], 0), our balance 1000 CKB, and the 50 CKB expired HTLC.
    let initial_witness_body = settlement_data_to_witness(
        &settlement_data,
        true,
        channel_data.local_settlement_pubkey(),
        channel_data.remote_settlement_key,
    );
    let mut prev_sw =
        SettlementWitness::build_from_witness(&[&[0x01], initial_witness_body.as_slice()].concat())
            .expect("valid initial settlement witness");
    prev_sw.unlocks.push(Unlock {
        unlock_type: 0xFE,
        with_preimage: false,
        signature: [0u8; 65],
        preimage: None,
    });
    let mut current_sw = prev_sw.clone();
    assert!(current_sw.update());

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
    args.extend_from_slice(&blake160(&current_sw.to_witness()).0);
    args.push(1);
    args.push(ChannelFeatures::V2.bits());
    let commitment_lock = get_script_by_contract(Contract::CommitmentLock, &args);
    let commitment_output = CellOutput::new_builder()
        .capacity(105_000_000_000u64) // 1000 CKB our balance + 50 CKB expired HTLC
        .lock(commitment_lock)
        .build();
    let commitment_cell = Cell {
        output: commitment_output.clone().into(),
        output_data: Some(ckb_jsonrpc_types::JsonBytes::from_vec(vec![])),
        out_point: OutPoint::new(Byte32::from([28u8; 32]), 0).into(),
        block_number: 2u64.into(),
        tx_index: 1u32.into(),
    };

    let signer = LocalSigner::new(SecretKey::from_slice(&[27u8; 32]).unwrap());
    let mut collector = SettlementFeeCollector(ckb_sdk::traits::LiveCell {
        output: CellOutput::new_builder()
            .capacity(200_000_000_000u64)
            .lock(get_script_by_contract(
                Contract::Secp256k1Lock,
                signer.pubkey_hash(),
            ))
            .build(),
        output_data: Default::default(),
        out_point: OutPoint::new(Byte32::from([27u8; 32]), 0),
        block_number: 1,
        tx_index: 1,
    });
    let store = TestWatchtowerStore::default();
    store
        .channels
        .lock()
        .unwrap()
        .push((NodeId::local(), channel_data.clone()));
    let tracked = tracked_settlement_tlcs(&settlement_data, true, ChannelFeatures::V2);

    let tx = build_settlement_tx(
        &Default::default(),
        commitment_cell,
        EpochNumberWithFraction::new(10, 0, 1),
        EpochNumberWithFraction::new(13, 0, 1),
        3_000, // HTLC expired, no preimage
        &NodeId::local(),
        true,
        channel_data,
        &settlement_data,
        Some(prev_sw),
        &tracked,
        &signer,
        &mut collector,
        &store,
    )
    .expect("build terminal sweep settlement")
    .expect("must produce terminal sweep tx");

    assert_eq!(
        tx.outputs().len(),
        1,
        "terminal sweep must emit 1 output instead of an under-capacity CommitmentLock output[0]"
    );
    let output0 = tx.outputs().get(0).unwrap();
    let cap0: u64 = output0.capacity().unpack();
    let occ0 = output0
        .occupied_capacity(Capacity::bytes(0).unwrap())
        .unwrap()
        .as_u64();
    assert!(cap0 >= occ0, "output[0] capacity {cap0} < occupied {occ0}");
    assert!(matches!(
        classify_settlement_transition(&commitment_output, &[], &tx.data(), 0),
        SettlementTransition::Terminal { .. }
    ));
}

#[test]
fn test_build_settlement_tx_external_signer_does_not_orphan_claimable_htlc_when_other_settled() {
    use crate::ckb::settlement::{classify_settlement_transition, SettlementTransition};
    use crate::fiber::onchain_tlc_reconcile::tracked_settlement_tlcs;
    use crate::fiber::types::HashAlgorithm;
    use fiber_types::SettlementTlc;

    let local_settlement_pubkey = Privkey::from(&[31u8; 32]).pubkey();
    let remote_settlement_key = Privkey::from(&[32u8; 32]).pubkey();
    let payment_hash = Hash256::from([0x41u8; 32]);

    // External signer channel: our balance is 2000 CKB (>= EXTERNAL_SELF_FUNDABLE_CKB_MIN_CAPACITY),
    // and we also have an expired our-offered HTLC (1000 CKB) claimable by timeout.
    // Counterparty already settled (other_slot == [0; 20]).
    let settlement_data = SettlementData {
        local_amount: 200_000_000_000,
        remote_amount: 50_000_000_000,
        tlcs: vec![SettlementTlc {
            tlc_id: TLCId::Offered(0),
            payment_amount: 100_000_000_000,
            payment_hash,
            hash_algorithm: HashAlgorithm::CkbHash,
            expiry: 1_000,
            local_key: None,
            local_key_pubkey: Some(local_settlement_pubkey),
            local_key_commitment_number: Some(0),
            remote_key: remote_settlement_key,
        }],
    };
    let channel_data = ChannelData {
        channel_id: Hash256::from([39u8; 32]),
        funding_udt_type_script: None,
        local_settlement_key: None,
        local_settlement_key_pubkey: Some(local_settlement_pubkey),
        remote_settlement_key,
        local_funding_pubkey: Privkey::from(&[33u8; 32]).pubkey(),
        remote_funding_pubkey: Privkey::from(&[34u8; 32]).pubkey(),
        remote_settlement_data: settlement_data.clone(),
        pending_remote_settlement_data: settlement_data.clone(),
        local_settlement_data: settlement_data.clone(),
        revocation_data: None,
        channel_features: ChannelFeatures::V2,
    };

    let initial_witness_body = settlement_data_to_witness(
        &settlement_data,
        true,
        channel_data.local_settlement_pubkey(),
        channel_data.remote_settlement_key,
    );
    let mut prev_sw =
        SettlementWitness::build_from_witness(&[&[0x01], initial_witness_body.as_slice()].concat())
            .expect("valid initial settlement witness");
    prev_sw.unlocks.push(Unlock {
        unlock_type: 0xFE,
        with_preimage: false,
        signature: [0u8; 65],
        preimage: None,
    });
    let mut current_sw = prev_sw.clone();
    assert!(current_sw.update());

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
    args.extend_from_slice(&blake160(&current_sw.to_witness()).0);
    args.push(1);
    args.push(ChannelFeatures::V2.bits());
    let commitment_lock = get_script_by_contract(Contract::CommitmentLock, &args);
    let commitment_output = CellOutput::new_builder()
        .capacity(300_000_000_000u64) // 2000 CKB balance + 1000 CKB HTLC
        .lock(commitment_lock)
        .build();
    let commitment_cell = Cell {
        output: commitment_output.clone().into(),
        output_data: Some(ckb_jsonrpc_types::JsonBytes::from_vec(vec![])),
        out_point: OutPoint::new(Byte32::from([38u8; 32]), 0).into(),
        block_number: 2u64.into(),
        tx_index: 1u32.into(),
    };

    let signer = LocalSigner::new(SecretKey::from_slice(&[37u8; 32]).unwrap());
    let mut collector = SettlementFeeCollector(ckb_sdk::traits::LiveCell {
        output: CellOutput::new_builder()
            .capacity(200_000_000_000u64)
            .lock(get_script_by_contract(
                Contract::Secp256k1Lock,
                signer.pubkey_hash(),
            ))
            .build(),
        output_data: Default::default(),
        out_point: OutPoint::new(Byte32::from([37u8; 32]), 0),
        block_number: 1,
        tx_index: 1,
    });
    let store = TestWatchtowerStore::default();
    store
        .channels
        .lock()
        .unwrap()
        .push((NodeId::local(), channel_data.clone()));
    store.put_watchtower_signer(
        &NodeId::local(),
        &channel_data.channel_id,
        fiber_types::WatchtowerSignerState::External(Default::default()),
    );
    let tracked = tracked_settlement_tlcs(&settlement_data, true, ChannelFeatures::V2);

    // External signer queues a pending signing request and returns Ok(None).
    let res = build_settlement_tx(
        &Default::default(),
        commitment_cell,
        EpochNumberWithFraction::new(10, 0, 1),
        EpochNumberWithFraction::new(13, 0, 1),
        3_000,
        &NodeId::local(),
        true,
        channel_data.clone(),
        &settlement_data,
        Some(prev_sw),
        &tracked,
        &signer,
        &mut collector,
        &store,
    )
    .expect("build external settlement request");
    assert!(res.is_none());

    let fiber_types::WatchtowerSignerState::External(ext) =
        store.get_watchtower_signer(&NodeId::local(), &channel_data.channel_id)
    else {
        panic!("expected external signer state");
    };
    assert_eq!(ext.pending_requests.len(), 1);
    let req = ext.pending_requests.values().next().unwrap();
    let raw_witness = req
        .content
        .transaction
        .witnesses()
        .get(0)
        .unwrap()
        .raw_data();
    let parsed =
        SettlementWitness::build_from_witness(&raw_witness[XUDT_COMPATIBLE_WITNESS.len()..])
            .expect("valid settlement witness");
    assert_eq!(
        parsed.unlocks[0].unlock_type, 0,
        "must claim HTLC 0 first instead of issuing a terminal balance sweep that orphans the HTLC"
    );
    assert!(matches!(
        classify_settlement_transition(&commitment_output, &[], &req.content.transaction, 0),
        SettlementTransition::Successor { .. }
    ));
}

#[test]
fn test_unlock_debug_redacts_preimage_and_signature() {
    let unlock = Unlock {
        unlock_type: 0,
        with_preimage: true,
        signature: [0xcd; 65],
        preimage: Some(Hash256::from([0xab; 32])),
    };
    let formatted = format!("{unlock:?}");
    assert!(
        !formatted.contains("abababab"),
        "Unlock Debug output must not leak hex preimage: {formatted}"
    );
    assert!(
        !formatted.contains("205, 205"),
        "Unlock Debug output must not leak raw signature bytes: {formatted}"
    );
    assert!(
        formatted.contains("[REDACTED]"),
        "Unlock Debug output should indicate redaction: {formatted}"
    );
}
