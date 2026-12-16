use std::collections::{HashMap, HashSet};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex,
};

use ckb_jsonrpc_types::{CellWithStatus, JsonBytes};
use ckb_sdk::rpc::ckb_indexer::{Cell, CellType, Order, Pagination, SearchKey, Tx, TxWithCell};
use ckb_sdk::util::blake160;
use ckb_types::{
    core::{ScriptHashType, TransactionBuilder, TransactionView},
    packed::{CellInput, CellOutput, OutPoint, Script},
    prelude::*,
    H256,
};
use fiber_types::{channel_v2_validation::XUDT_COMPATIBLE_WITNESS, ChannelFeatures, Hash256};

use crate::ckb::{
    client::{CkbChainClient, GetShutdownTxResponse, GetTxResponse},
    contracts::{get_script_by_contract, Contract},
    settlement::{
        classify_settlement_transition, has_live_settlement_cell, Htlc, SettlementTransition,
        SettlementWitness, Unlock, MAX_SETTLEMENT_HOPS, REVOCATION_WITNESS_LEN,
    },
};

#[derive(Clone, Default)]
struct FakeChainClient {
    live_outpoints: Arc<Mutex<HashSet<OutPoint>>>,
    txs: Arc<Mutex<HashMap<H256, TransactionView>>>,
    indexer_txs: Arc<Mutex<Vec<(Script, Tx)>>>,
    live_cell_calls: Arc<AtomicUsize>,
    get_transactions_calls: Arc<AtomicUsize>,
    get_transaction_calls: Arc<AtomicUsize>,
}

impl FakeChainClient {
    fn set_live(&self, outpoint: OutPoint) {
        self.live_outpoints.lock().unwrap().insert(outpoint);
    }

    fn set_tx(&self, tx: TransactionView) {
        let hash: H256 = tx.hash().unpack();
        self.txs.lock().unwrap().insert(hash, tx);
    }

    fn index_tx(&self, lock: Script, tx_hash: H256, io_type: CellType, io_index: u32) {
        self.indexer_txs.lock().unwrap().push((
            lock,
            Tx::Ungrouped(TxWithCell {
                tx_hash,
                block_number: 1u64.into(),
                tx_index: 0u32.into(),
                io_index: io_index.into(),
                io_type,
            }),
        ));
    }

    fn record_spend(&self, lock: Script, tx: &TransactionView, io_index: u32) -> OutPoint {
        self.set_tx(tx.clone());
        self.index_tx(lock, tx.hash().unpack(), CellType::Input, io_index);
        OutPoint::new(tx.hash(), 0)
    }
}

#[async_trait::async_trait]
impl CkbChainClient for FakeChainClient {
    async fn get_transaction(&self, hash: H256) -> Result<GetTxResponse, anyhow::Error> {
        self.get_transaction_calls.fetch_add(1, Ordering::SeqCst);
        Ok(match self.txs.lock().unwrap().get(&hash).cloned() {
            Some(tx) => GetTxResponse {
                transaction: Some(tx),
                tx_status: ckb_types::core::tx_pool::TxStatus::Unknown,
            },
            None => GetTxResponse::default(),
        })
    }

    async fn get_cells(
        &self,
        _search_key: SearchKey,
        _order: Order,
        _limit: u32,
        _after: Option<JsonBytes>,
    ) -> Result<Pagination<Cell>, anyhow::Error> {
        panic!("forward-walk must not call get_cells");
    }

    async fn get_transactions(
        &self,
        search_key: SearchKey,
        _order: Order,
        limit: u32,
        after: Option<JsonBytes>,
    ) -> Result<Pagination<Tx>, anyhow::Error> {
        self.get_transactions_calls.fetch_add(1, Ordering::SeqCst);
        let target_script: Script = search_key.script.into();
        let all: Vec<Tx> = self
            .indexer_txs
            .lock()
            .unwrap()
            .iter()
            .filter(|(script, _)| *script == target_script)
            .map(|(_, tx)| tx.clone())
            .collect();
        let offset = after
            .as_ref()
            .and_then(|c| c.as_bytes().try_into().ok().map(u32::from_le_bytes))
            .unwrap_or(0) as usize;
        let end = (offset + limit as usize).min(all.len());
        let objects = if offset < all.len() {
            all[offset..end].to_vec()
        } else {
            Vec::new()
        };
        let last_cursor = if end < all.len() {
            JsonBytes::from_vec((end as u32).to_le_bytes().to_vec())
        } else {
            JsonBytes::default()
        };
        Ok(Pagination {
            objects,
            last_cursor,
        })
    }

    async fn get_block_timestamp(
        &self,
        _block_hash: Hash256,
    ) -> Result<Option<u64>, anyhow::Error> {
        Ok(None)
    }

    async fn get_shutdown_tx(
        &self,
        _funding_lock_script: Script,
    ) -> Result<Option<GetShutdownTxResponse>, anyhow::Error> {
        Ok(None)
    }

    async fn get_live_cell(
        &self,
        out_point: OutPoint,
        _with_data: bool,
    ) -> Result<CellWithStatus, anyhow::Error> {
        self.live_cell_calls.fetch_add(1, Ordering::SeqCst);
        let status = if self.live_outpoints.lock().unwrap().contains(&out_point) {
            "live"
        } else {
            "unknown"
        };
        Ok(CellWithStatus {
            cell: None,
            status: status.to_owned(),
            block_hash: None,
        })
    }
}

pub(crate) fn make_commitment_lock(prefix: &[u8], witness_body: &[u8], settled_flag: u8) -> Script {
    assert_eq!(prefix.len(), 36);
    let mut args = prefix.to_vec();
    args.extend_from_slice(&blake160(witness_body).0);
    args.push(settled_flag);
    args.push(ChannelFeatures::V2.bits());
    get_script_by_contract(Contract::CommitmentLock, &args)
}

pub(crate) fn make_htlc(tag: u8, amount: u128) -> Htlc {
    Htlc {
        htlc_type: 0,
        payment_amount: amount,
        payment_hash: [tag; 32].to_vec(),
        remote_htlc_pubkey_hash: [4u8; 20],
        local_htlc_pubkey_hash: [5u8; 20],
        htlc_expiry: 0,
    }
}

pub(crate) fn make_unlock(unlock_type: u8) -> Unlock {
    Unlock {
        unlock_type,
        with_preimage: false,
        signature: [0u8; 65],
        preimage: None,
    }
}

pub(crate) fn make_settlement_witness(witness_body: &[u8], unlocks: &[Unlock]) -> Vec<u8> {
    let mut w = [
        XUDT_COMPATIBLE_WITNESS.as_slice(),
        &[unlocks.len() as u8],
        witness_body,
    ]
    .concat();
    for u in unlocks {
        w.extend_from_slice(&u.to_witness());
    }
    w
}

fn make_sw(htlcs: Vec<Htlc>, remote: u128, local: u128) -> SettlementWitness {
    SettlementWitness {
        pending_htlc_count: htlcs.len(),
        pending_htlcs: htlcs,
        settlement_remote_pubkey_hash: [6u8; 20],
        settlement_remote_amount: remote,
        settlement_local_pubkey_hash: [7u8; 20],
        settlement_local_amount: local,
        unlocks: vec![],
    }
}

fn advance_sw(sw: &SettlementWitness, unlock_type: u8) -> (SettlementWitness, Unlock) {
    let unlock = make_unlock(unlock_type);
    let mut next = sw.clone();
    next.unlocks = vec![unlock.clone()];
    assert!(next.update());
    (next, unlock)
}

fn make_cell(capacity: u64, lock: Script) -> CellOutput {
    CellOutput::new_builder()
        .capacity(capacity)
        .lock(lock)
        .build()
}

fn build_spend_tx(
    prev_outpoint: OutPoint,
    output: Option<CellOutput>,
    witness: Vec<u8>,
) -> TransactionView {
    let mut builder = TransactionBuilder::default()
        .input(
            CellInput::new_builder()
                .previous_output(prev_outpoint)
                .build(),
        )
        .witness(witness.pack());
    if let Some(output) = output {
        builder = builder
            .output(output)
            .output_data(ckb_types::packed::Bytes::default());
    }
    builder.build()
}

#[tokio::test]
async fn live_first_outpoint_returns_true_in_single_rpc() {
    let prefix = [1u8; 36];
    let sw0 = make_sw(vec![], 2_000, 3_000);
    let first_output = make_cell(
        5_000,
        make_commitment_lock(&prefix, &sw0.to_witness(), 0x00),
    );
    let first_outpoint = OutPoint::new([0x11u8; 32].pack(), 0);

    let client = FakeChainClient::default();
    client.set_live(first_outpoint.clone());

    let live = has_live_settlement_cell(&client, &first_outpoint, &first_output, &[])
        .await
        .expect("live cell check should succeed");
    assert!(live);
    assert_eq!(client.live_cell_calls.load(Ordering::SeqCst), 1);
    assert_eq!(client.get_transactions_calls.load(Ordering::SeqCst), 0);
    assert_eq!(client.get_transaction_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn terminal_two_parties_all_settled_with_spoofed_live_output_returns_false() {
    let prefix = [2u8; 36];
    let sw0 = make_sw(vec![make_htlc(1, 1_000)], 2_000, 3_000);
    let first_lock = make_commitment_lock(&prefix, &sw0.to_witness(), 0x00);
    let first_output = make_cell(6_000, first_lock.clone());
    let first_outpoint = OutPoint::new([0x21u8; 32].pack(), 0);

    // Hop 1: remote party unlocks -> successor output[0]
    let (sw1, unlock_remote) = advance_sw(&sw0, 0xFE);
    let step1_lock = make_commitment_lock(&prefix, &sw1.to_witness(), 0x01);
    let step1_tx = build_spend_tx(
        first_outpoint.clone(),
        Some(make_cell(4_000, step1_lock.clone())),
        make_settlement_witness(&sw0.to_witness(), &[unlock_remote]),
    );

    // Hop 2: local party unlocks -> two_parties_all_settled (Terminal) with spoofed live output[0]
    let (sw2, unlock_local) = advance_sw(&sw1, 0xFF);
    let client = FakeChainClient::default();
    let step1_outpoint = client.record_spend(first_lock, &step1_tx, 0);
    let terminal_tx = build_spend_tx(
        step1_outpoint,
        Some(make_cell(
            9_999_999,
            make_commitment_lock(&prefix, &sw2.to_witness(), 0x01),
        )),
        make_settlement_witness(&sw1.to_witness(), &[unlock_local]),
    );
    let spoofed_outpoint = client.record_spend(step1_lock, &terminal_tx, 0);
    client.set_live(spoofed_outpoint);

    let live = has_live_settlement_cell(&client, &first_outpoint, &first_output, &[])
        .await
        .expect("terminal settlement should return Ok(false)");
    assert!(!live);
}

#[tokio::test]
async fn terminal_new_amount_zero_with_spoofed_live_output_returns_false() {
    let prefix = [3u8; 36];
    let sw0 = make_sw(vec![make_htlc(2, 1_000)], 0, 0);
    let first_lock = make_commitment_lock(&prefix, &sw0.to_witness(), 0x00);
    let first_output = make_cell(1_000, first_lock.clone());
    let first_outpoint = OutPoint::new([0x31u8; 32].pack(), 0);

    let (sw1, unlock_htlc0) = advance_sw(&sw0, 0);
    let terminal_tx = build_spend_tx(
        first_outpoint.clone(),
        Some(make_cell(
            9_999_999,
            make_commitment_lock(&prefix, &sw1.to_witness(), 0x01),
        )),
        make_settlement_witness(&sw0.to_witness(), &[unlock_htlc0]),
    );

    let client = FakeChainClient::default();
    let spoofed_outpoint = client.record_spend(first_lock, &terminal_tx, 0);
    client.set_live(spoofed_outpoint);

    let live = has_live_settlement_cell(&client, &first_outpoint, &first_output, &[])
        .await
        .expect("new_amount == 0 terminal settlement should return Ok(false)");
    assert!(!live);
}

#[tokio::test]
async fn revocation_spending_first_outpoint_returns_false_and_short_revocation_fails_closed() {
    let prefix = [4u8; 36];
    let sw0 = make_sw(vec![], 2_000, 3_000);
    let first_lock = make_commitment_lock(&prefix, &sw0.to_witness(), 0x00);
    let first_output = make_cell(5_000, first_lock.clone());
    let first_outpoint = OutPoint::new([0x41u8; 32].pack(), 0);

    // Valid full-length revocation witness (121 bytes)
    let mut rev_witness = Vec::with_capacity(REVOCATION_WITNESS_LEN);
    rev_witness.extend_from_slice(&XUDT_COMPATIBLE_WITNESS);
    rev_witness.push(0x00);
    rev_witness.extend_from_slice(&[0xAB; REVOCATION_WITNESS_LEN - 17]);
    let rev_tx = build_spend_tx(
        first_outpoint.clone(),
        Some(first_output.clone()),
        rev_witness,
    );
    assert_eq!(
        classify_settlement_transition(&first_output, &[], &rev_tx.data(), 0),
        SettlementTransition::Revocation
    );

    let client = FakeChainClient::default();
    let rev_outpoint = client.record_spend(first_lock.clone(), &rev_tx, 0);
    client.set_live(rev_outpoint);

    let live = has_live_settlement_cell(&client, &first_outpoint, &first_output, &[])
        .await
        .expect("revocation should end settlement chain");
    assert!(!live);

    // Truncated revocation witness (< REVOCATION_WITNESS_LEN) fails closed
    let short_rev_witness = [XUDT_COMPATIBLE_WITNESS.as_slice(), &[0x00], &[0xAA; 20]].concat();
    let short_rev_tx = build_spend_tx(first_outpoint.clone(), None, short_rev_witness);
    let client_bad = FakeChainClient::default();
    client_bad.record_spend(first_lock, &short_rev_tx, 0);

    assert!(
        has_live_settlement_cell(&client_bad, &first_outpoint, &first_output, &[])
            .await
            .is_err(),
        "truncated revocation witness must fail closed"
    );
}

#[tokio::test]
async fn multi_hop_with_decoy_inputs_and_paginated_exact_lock_decoys_finds_live_successor() {
    let prefix = [5u8; 36];
    let sw0 = make_sw(
        vec![make_htlc(10, 1_000), make_htlc(11, 1_000)],
        2_000,
        3_000,
    );
    let first_lock = make_commitment_lock(&prefix, &sw0.to_witness(), 0x00);
    let first_output = make_cell(7_000, first_lock.clone());
    let first_outpoint = OutPoint::new([0x51u8; 32].pack(), 0);

    // Hop 1: unlock HTLC 0 -> remaining 6_000
    let (sw1, unlock_htlc0) = advance_sw(&sw0, 0);
    let step1_lock = make_commitment_lock(&prefix, &sw1.to_witness(), 0x01);
    let step1_tx = build_spend_tx(
        first_outpoint.clone(),
        Some(make_cell(6_000, step1_lock.clone())),
        make_settlement_witness(&sw0.to_witness(), &[unlock_htlc0]),
    );
    let step1_outpoint = OutPoint::new(step1_tx.hash(), 0);

    // Hop 2: multi-input tx with decoy input[0] and real step1_outpoint at input[1]
    let (sw2, unlock_remote) = advance_sw(&sw1, 0xFE);
    let step2_tx = TransactionBuilder::default()
        .input(
            CellInput::new_builder()
                .previous_output(OutPoint::new([0xAAu8; 32].pack(), 0))
                .build(),
        )
        .input(
            CellInput::new_builder()
                .previous_output(step1_outpoint)
                .build(),
        )
        .output(make_cell(
            4_000,
            make_commitment_lock(&prefix, &sw2.to_witness(), 0x01),
        ))
        .output_data(ckb_types::packed::Bytes::default())
        .witness([0u8; 16].pack())
        .witness(make_settlement_witness(&sw1.to_witness(), &[unlock_remote]).pack())
        .build();

    let client = FakeChainClient::default();
    // Insert >100 exact-lock decoy entries (both Output and decoy Input txs) ahead of step1_tx
    // to force multi-page pagination in find_spending_tx.
    for i in 0..105u32 {
        let mut fake_prev = [0u8; 32];
        fake_prev[0..4].copy_from_slice(&i.to_le_bytes());
        let decoy_tx = TransactionBuilder::default()
            .input(
                CellInput::new_builder()
                    .previous_output(OutPoint::new(fake_prev.pack(), 0))
                    .build(),
            )
            .build();
        let decoy_hash: H256 = decoy_tx.hash().unpack();
        client.set_tx(decoy_tx);
        let io_type = if i % 2 == 0 {
            CellType::Output
        } else {
            CellType::Input
        };
        client.index_tx(first_lock.clone(), decoy_hash, io_type, 0);
    }

    client.record_spend(first_lock, &step1_tx, 0);
    let step2_outpoint = client.record_spend(step1_lock, &step2_tx, 1);
    client.set_live(step2_outpoint);

    let live = has_live_settlement_cell(&client, &first_outpoint, &first_output, &[])
        .await
        .expect("multi-hop forward walk across paginated decoys should succeed");
    assert!(live);
    // Page 1 (100 decoys) + Page 2 (5 decoys + step1_tx) for hop 1, plus 1 page for hop 2 = 3 calls
    assert_eq!(client.get_transactions_calls.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn dead_outpoint_with_unindexed_spending_tx_fails_closed() {
    let prefix = [6u8; 36];
    let sw0 = make_sw(vec![], 2_000, 3_000);
    let first_output = make_cell(
        5_000,
        make_commitment_lock(&prefix, &sw0.to_witness(), 0x00),
    );
    let first_outpoint = OutPoint::new([0x61u8; 32].pack(), 0);

    // Outpoint is NOT live, and indexer has not yet indexed its spending tx.
    let client = FakeChainClient::default();
    let err = has_live_settlement_cell(&client, &first_outpoint, &first_output, &[])
        .await
        .expect_err("indexer lag must fail closed");
    assert!(
        err.to_string().contains("no committed spending tx"),
        "unexpected error: {err}"
    );
}

#[tokio::test]
async fn max_real_256_hop_chain_succeeds() {
    let prefix = [7u8; 36];
    let htlcs: Vec<Htlc> = (0..255).map(|i| make_htlc(i as u8, 1)).collect();
    let mut cur_sw = make_sw(htlcs, 1_000, 1_000);
    let mut cur_cap = 2_255u64;
    let mut cur_lock = make_commitment_lock(&prefix, &cur_sw.to_witness(), 0x00);
    let first_output = make_cell(cur_cap, cur_lock.clone());
    let first_outpoint = OutPoint::new([0x71u8; 32].pack(), 0);
    let mut cur_outpoint = first_outpoint.clone();

    let client = FakeChainClient::default();
    // 255 HTLC unlocks (1 shannon each) + 1 remote party unlock (1_000) = 256 hops (< MAX_SETTLEMENT_HOPS = 258)
    for (unlock_type, delta) in (0..255).map(|_| (0u8, 1u64)).chain([(0xFE, 1_000)]) {
        let (next_sw, unlock) = advance_sw(&cur_sw, unlock_type);
        cur_cap -= delta;
        let next_lock = make_commitment_lock(&prefix, &next_sw.to_witness(), 0x01);
        let tx = build_spend_tx(
            cur_outpoint,
            Some(make_cell(cur_cap, next_lock.clone())),
            make_settlement_witness(&cur_sw.to_witness(), &[unlock]),
        );
        cur_outpoint = client.record_spend(cur_lock, &tx, 0);
        cur_sw = next_sw;
        cur_lock = next_lock;
    }
    client.set_live(cur_outpoint);

    assert_eq!(MAX_SETTLEMENT_HOPS, 258);
    let live = has_live_settlement_cell(&client, &first_outpoint, &first_output, &[])
        .await
        .expect("max real 256-hop chain must succeed");
    assert!(live);
}

#[tokio::test]
async fn exceeding_max_settlement_hops_fails_closed() {
    // Chain MAX_SETTLEMENT_HOPS (258) synthetic Successor transitions where remote is already
    // zeroed (0xFE unlocks 0 while local_amount > 0), verifying the hop cap fails closed (Err)
    // rather than failing open (Ok(false)).
    let prefix = [8u8; 36];
    let mut sw = make_sw(vec![], 0, 1_000);
    sw.settlement_remote_pubkey_hash = [0u8; 20];
    let witness_body = sw.to_witness();
    let first_lock = make_commitment_lock(&prefix, &witness_body, 0x00);
    let successor_lock = make_commitment_lock(&prefix, &witness_body, 0x01);
    let first_output = make_cell(1_000, first_lock.clone());
    let successor_output = make_cell(1_000, successor_lock.clone());
    let first_outpoint = OutPoint::new([0x81u8; 32].pack(), 0);
    let witness = make_settlement_witness(&witness_body, &[make_unlock(0xFE)]);

    let client = FakeChainClient::default();
    let mut cur_outpoint = first_outpoint.clone();
    let mut cur_lock = first_lock;
    for _ in 0..MAX_SETTLEMENT_HOPS {
        let tx = build_spend_tx(
            cur_outpoint,
            Some(successor_output.clone()),
            witness.clone(),
        );
        cur_outpoint = client.record_spend(cur_lock, &tx, 0);
        cur_lock = successor_lock.clone();
    }
    client.set_live(cur_outpoint);

    let err = has_live_settlement_cell(&client, &first_outpoint, &first_output, &[])
        .await
        .expect_err("exceeding MAX_SETTLEMENT_HOPS must fail closed");
    assert!(
        err.to_string()
            .contains(&format!("exceeded {MAX_SETTLEMENT_HOPS} hops")),
        "unexpected error: {err}"
    );
}

#[tokio::test]
async fn invalid_initial_lock_args_fails_closed() {
    let invalid_lock = Script::new_builder()
        .code_hash([0x42u8; 32].pack())
        .hash_type(ScriptHashType::Data1)
        .args([0u8; 56].pack()) // legacy 56-byte args (non-V2)
        .build();
    let output = make_cell(5_000, invalid_lock);
    let outpoint = OutPoint::new([0x91u8; 32].pack(), 0);
    let client = FakeChainClient::default();

    let err = has_live_settlement_cell(&client, &outpoint, &output, &[])
        .await
        .expect_err("non-V2 initial lock args must fail closed");
    assert!(
        err.to_string()
            .contains("invalid initial commitment lock args"),
        "unexpected error: {err}"
    );
}
