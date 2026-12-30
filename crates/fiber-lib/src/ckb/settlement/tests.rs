use std::collections::{HashMap, HashSet};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex,
};

use ckb_jsonrpc_types::{CellWithStatus, JsonBytes};
use ckb_sdk::rpc::ckb_indexer::{
    Cell, CellType, Order, Pagination, SearchKey, Tx, TxWithCell, TxWithCells,
};
use ckb_sdk::util::blake160;
use ckb_types::{
    bytes::Bytes,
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
        check_settlement_liveness, check_settlement_liveness_with_budget,
        classify_settlement_transition, Htlc, SettlementCheckOutcome, SettlementTransition,
        SettlementWalkCursor, SettlementWitness, Unlock, MAX_SETTLEMENT_HOPS,
        REVOCATION_WITNESS_LEN,
    },
};

#[derive(Clone, Default)]
struct FakeChainClient {
    live_outpoints: Arc<Mutex<HashSet<OutPoint>>>,
    txs: Arc<Mutex<HashMap<H256, TransactionView>>>,
    indexer_txs: Arc<Mutex<Vec<(Script, Tx)>>>,
    recorded_search_keys: Arc<Mutex<Vec<SearchKey>>>,
    live_cell_calls: Arc<AtomicUsize>,
    get_transactions_calls: Arc<AtomicUsize>,
    get_transaction_calls: Arc<AtomicUsize>,
}

impl FakeChainClient {
    fn set_live(&self, outpoint: OutPoint) {
        self.live_outpoints.lock().unwrap().insert(outpoint);
    }

    fn set_not_live(&self, outpoint: &OutPoint) {
        self.live_outpoints.lock().unwrap().remove(outpoint);
    }

    fn set_tx(&self, tx: TransactionView) {
        let hash: H256 = tx.hash().unpack();
        self.txs.lock().unwrap().insert(hash, tx);
    }

    fn index_tx(&self, lock: Script, tx_hash: H256, io_type: CellType, io_index: u32) {
        self.index_tx_at_block(lock, tx_hash, 1, io_type, io_index);
    }

    fn index_tx_at_block(
        &self,
        lock: Script,
        tx_hash: H256,
        block_number: u64,
        io_type: CellType,
        io_index: u32,
    ) {
        self.indexer_txs.lock().unwrap().push((
            lock,
            Tx::Ungrouped(TxWithCell {
                tx_hash,
                block_number: block_number.into(),
                tx_index: 0u32.into(),
                io_index: io_index.into(),
                io_type,
            }),
        ));
    }

    fn index_grouped_tx(
        &self,
        lock: Script,
        tx_hash: H256,
        block_number: u64,
        cells: Vec<(CellType, u32)>,
    ) {
        self.indexer_txs.lock().unwrap().push((
            lock,
            Tx::Grouped(TxWithCells {
                tx_hash,
                block_number: block_number.into(),
                tx_index: 0u32.into(),
                cells: cells.into_iter().map(|(t, i)| (t, i.into())).collect(),
            }),
        ));
    }

    fn record_spend(&self, lock: Script, tx: &TransactionView, io_index: u32) -> OutPoint {
        self.record_spend_at_block(lock, tx, 1, io_index)
    }

    fn record_spend_at_block(
        &self,
        lock: Script,
        tx: &TransactionView,
        block_number: u64,
        io_index: u32,
    ) -> OutPoint {
        self.set_tx(tx.clone());
        self.index_tx_at_block(
            lock,
            tx.hash().unpack(),
            block_number,
            CellType::Input,
            io_index,
        );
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
        self.recorded_search_keys
            .lock()
            .unwrap()
            .push(search_key.clone());
        let block_range = search_key
            .filter
            .as_ref()
            .and_then(|f| f.block_range)
            .map(|[from, to]| (u64::from(from), u64::from(to)));
        let target_script: Script = search_key.script.into();
        let all: Vec<Tx> = self
            .indexer_txs
            .lock()
            .unwrap()
            .iter()
            .filter(|(script, tx)| {
                if *script != target_script {
                    return false;
                }
                if let Some((from, to)) = block_range {
                    let bn = match tx {
                        Tx::Ungrouped(t) => u64::from(t.block_number),
                        Tx::Grouped(t) => u64::from(t.block_number),
                    };
                    if bn < from || bn >= to {
                        return false;
                    }
                }
                true
            })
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

async fn run_to_completion<C: CkbChainClient>(
    client: &C,
    first_outpoint: &OutPoint,
    first_output: &CellOutput,
    first_output_data: &[u8],
) -> Result<bool, anyhow::Error> {
    let mut cursor: Option<SettlementWalkCursor> = None;
    loop {
        match check_settlement_liveness(
            client,
            first_outpoint,
            first_output,
            Bytes::copy_from_slice(first_output_data),
            None,
            &mut cursor,
        )
        .await?
        {
            SettlementCheckOutcome::Live(_) => return Ok(true),
            SettlementCheckOutcome::Completed => return Ok(false),
            SettlementCheckOutcome::InProgress(_) => continue,
        }
    }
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

    let live = run_to_completion(&client, &first_outpoint, &first_output, &[])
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

    let live = run_to_completion(&client, &first_outpoint, &first_output, &[])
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

    let live = run_to_completion(&client, &first_outpoint, &first_output, &[])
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

    let live = run_to_completion(&client, &first_outpoint, &first_output, &[])
        .await
        .expect("revocation should end settlement chain");
    assert!(!live);

    // Truncated revocation witness (< REVOCATION_WITNESS_LEN) fails closed
    let short_rev_witness = [XUDT_COMPATIBLE_WITNESS.as_slice(), &[0x00], &[0xAA; 20]].concat();
    let short_rev_tx = build_spend_tx(first_outpoint.clone(), None, short_rev_witness);
    let client_bad = FakeChainClient::default();
    client_bad.record_spend(first_lock, &short_rev_tx, 0);

    assert!(
        run_to_completion(&client_bad, &first_outpoint, &first_output, &[])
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

    let live = run_to_completion(&client, &first_outpoint, &first_output, &[])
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
    let err = run_to_completion(&client, &first_outpoint, &first_output, &[])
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
    let live = run_to_completion(&client, &first_outpoint, &first_output, &[])
        .await
        .expect("max real 256-hop chain must succeed");
    assert!(live);
}

#[tokio::test]
async fn exceeding_max_settlement_hops_fails_closed() {
    // Chain MAX_SETTLEMENT_HOPS (258) synthetic Successor transitions where remote is already
    // zeroed (0xFE unlocks 0 while local_amount > 0), verifying the hop cap fails closed (Err)
    // rather than failing open (Ok(false)), even when resumed across multiple ticks.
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

    let err = run_to_completion(&client, &first_outpoint, &first_output, &[])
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

    let err = run_to_completion(&client, &outpoint, &output, &[])
        .await
        .expect_err("non-V2 initial lock args must fail closed");
    assert!(
        err.to_string()
            .contains("invalid initial commitment lock args"),
        "unexpected error: {err}"
    );
}

#[tokio::test]
async fn resumable_cursor_paginates_across_ticks_with_bounded_budget_until_completed() {
    let prefix = [9u8; 36];
    let sw0 = make_sw(vec![make_htlc(3, 1_000)], 0, 0);
    let first_lock = make_commitment_lock(&prefix, &sw0.to_witness(), 0x00);
    let first_output = make_cell(1_000, first_lock.clone());
    let first_outpoint = OutPoint::new([0x92u8; 32].pack(), 0);

    let (_sw1, unlock_htlc0) = advance_sw(&sw0, 0);
    let terminal_tx = build_spend_tx(
        first_outpoint.clone(),
        None,
        make_settlement_witness(&sw0.to_witness(), &[unlock_htlc0]),
    );

    let client = FakeChainClient::default();
    // Insert 205 grouped decoy transactions (2 full pages of 100 + 5 on page 3) ahead of
    // the genuine terminal spend so a 1-page-per-tick budget must resume across 3 ticks.
    for i in 0..205u32 {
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
        let cells = if i % 2 == 0 {
            vec![(CellType::Output, 0)]
        } else {
            vec![(CellType::Input, 0), (CellType::Output, 0)]
        };
        client.index_grouped_tx(first_lock.clone(), decoy_hash, 100 + i as u64, cells);
    }
    client.set_tx(terminal_tx.clone());
    client.index_grouped_tx(
        first_lock,
        terminal_tx.hash().unpack(),
        350,
        vec![(CellType::Input, 0)],
    );

    let mut cursor: Option<SettlementWalkCursor> = None;

    // Tick 1: bounded to 1 page -> InProgress with non-empty after_cursor.
    let outcome1 = check_settlement_liveness_with_budget(
        &client,
        &first_outpoint,
        &first_output,
        Bytes::new(),
        Some(100),
        &mut cursor,
        1,
    )
    .await
    .expect("tick 1 should succeed with InProgress");
    let c1 = match outcome1 {
        SettlementCheckOutcome::InProgress(c) => c,
        other => panic!("expected InProgress on tick 1, got {other:?}"),
    };
    assert!(c1.after_cursor.is_some());
    assert_eq!(cursor.as_ref(), Some(&c1));
    assert_eq!(client.get_transactions_calls.load(Ordering::SeqCst), 1);

    // Tick 2: resumes from tick 1 cursor -> InProgress with advanced after_cursor.
    let outcome2 = check_settlement_liveness_with_budget(
        &client,
        &first_outpoint,
        &first_output,
        Bytes::new(),
        Some(100),
        &mut cursor,
        1,
    )
    .await
    .expect("tick 2 should succeed with InProgress");
    let c2 = match outcome2 {
        SettlementCheckOutcome::InProgress(c) => c,
        other => panic!("expected InProgress on tick 2, got {other:?}"),
    };
    assert!(c2.after_cursor.is_some());
    assert_ne!(c2.after_cursor, c1.after_cursor);
    assert_eq!(client.get_transactions_calls.load(Ordering::SeqCst), 2);

    // Tick 3: resumes from tick 2 cursor -> finds genuine spend on page 3 -> Completed!
    let outcome3 = check_settlement_liveness_with_budget(
        &client,
        &first_outpoint,
        &first_output,
        Bytes::new(),
        Some(100),
        &mut cursor,
        1,
    )
    .await
    .expect("tick 3 should reach Completed");
    assert_eq!(outcome3, SettlementCheckOutcome::Completed);
    assert!(cursor.is_none(), "cursor must be cleared on completion");
    assert_eq!(client.get_transactions_calls.load(Ordering::SeqCst), 3);

    // Verify every indexer query used group_by_transaction = Some(true).
    let keys = client.recorded_search_keys.lock().unwrap();
    assert_eq!(keys.len(), 3);
    assert!(keys.iter().all(|k| k.group_by_transaction == Some(true)));
}

#[tokio::test]
async fn block_range_skips_pre_creation_decoy_history() {
    let prefix = [10u8; 36];
    let sw0 = make_sw(vec![make_htlc(4, 1_000)], 0, 0);
    let first_lock = make_commitment_lock(&prefix, &sw0.to_witness(), 0x00);
    let first_output = make_cell(1_000, first_lock.clone());
    let first_outpoint = OutPoint::new([0xA1u8; 32].pack(), 0);

    let (_sw1, unlock_htlc0) = advance_sw(&sw0, 0);
    let terminal_tx = build_spend_tx(
        first_outpoint.clone(),
        None,
        make_settlement_witness(&sw0.to_witness(), &[unlock_htlc0]),
    );

    let client = FakeChainClient::default();
    // 250 decoy self-spends at blocks 1..=250 (all before commitment creation at block 300).
    for i in 1..=250u32 {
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
        client.index_grouped_tx(
            first_lock.clone(),
            decoy_hash,
            i as u64,
            vec![(CellType::Input, 0), (CellType::Output, 0)],
        );
    }
    client.record_spend_at_block(first_lock, &terminal_tx, 305, 0);

    let mut cursor: Option<SettlementWalkCursor> = None;
    let outcome = check_settlement_liveness(
        &client,
        &first_outpoint,
        &first_output,
        Bytes::new(),
        Some(300),
        &mut cursor,
    )
    .await
    .expect("block_range should skip pre-creation decoys and complete");
    assert_eq!(outcome, SettlementCheckOutcome::Completed);
    assert!(cursor.is_none());
    // All 250 pre-creation decoys skipped: only 1 get_transactions + 1 get_transaction call.
    assert_eq!(client.get_transactions_calls.load(Ordering::SeqCst), 1);
    assert_eq!(client.get_transaction_calls.load(Ordering::SeqCst), 1);
    let keys = client.recorded_search_keys.lock().unwrap();
    assert_eq!(
        keys[0].filter.as_ref().and_then(|f| f.block_range),
        Some([300u64.into(), (i64::MAX as u64).into()])
    );
}

#[tokio::test]
async fn reorg_or_stale_cursor_resets_to_first_outpoint_and_recovers() {
    let prefix = [11u8; 36];
    let sw0 = make_sw(vec![make_htlc(5, 1_000)], 2_000, 3_000);
    let first_lock = make_commitment_lock(&prefix, &sw0.to_witness(), 0x00);
    let first_output = make_cell(6_000, first_lock.clone());
    let first_outpoint = OutPoint::new([0xB1u8; 32].pack(), 0);

    // Hop 1: remote party unlocks -> live successor step1_outpoint.
    let (sw1, unlock_remote) = advance_sw(&sw0, 0xFE);
    let step1_lock = make_commitment_lock(&prefix, &sw1.to_witness(), 0x01);
    let step1_tx = build_spend_tx(
        first_outpoint.clone(),
        Some(make_cell(4_000, step1_lock)),
        make_settlement_witness(&sw0.to_witness(), &[unlock_remote]),
    );

    let client = FakeChainClient::default();
    let step1_outpoint = client.record_spend_at_block(first_lock.clone(), &step1_tx, 10, 0);
    client.set_live(step1_outpoint.clone());

    let mut cursor: Option<SettlementWalkCursor> = None;
    let outcome1 = check_settlement_liveness(
        &client,
        &first_outpoint,
        &first_output,
        Bytes::new(),
        Some(5),
        &mut cursor,
    )
    .await
    .expect("tick 1 should find live successor");
    match outcome1 {
        SettlementCheckOutcome::Live(c) => assert_eq!(c.outpoint, step1_outpoint),
        other => panic!("expected Live(step1_outpoint), got {other:?}"),
    }

    // Simulate a reorg: step1_outpoint disappears (neither live nor spent) and first_outpoint
    // is instead spent by a revocation tx.
    client.set_not_live(&step1_outpoint);
    client.indexer_txs.lock().unwrap().clear();
    let mut rev_witness = Vec::with_capacity(REVOCATION_WITNESS_LEN);
    rev_witness.extend_from_slice(&XUDT_COMPATIBLE_WITNESS);
    rev_witness.push(0x00);
    rev_witness.extend_from_slice(&[0xCD; REVOCATION_WITNESS_LEN - 17]);
    let rev_tx = build_spend_tx(first_outpoint.clone(), None, rev_witness);
    client.record_spend_at_block(first_lock, &rev_tx, 11, 0);

    // Tick 2: resuming from stale step1_outpoint reaches end of pagination -> Err + resets cursor.
    let err = check_settlement_liveness(
        &client,
        &first_outpoint,
        &first_output,
        Bytes::new(),
        Some(5),
        &mut cursor,
    )
    .await
    .expect_err("reorged-out cached outpoint must fail closed and reset cursor");
    assert!(err.to_string().contains("no committed spending tx"));
    assert!(
        cursor.is_none(),
        "stale cursor must be cleared after NotFound so next tick restarts from first_outpoint"
    );

    // Tick 3: starts fresh from first_outpoint, finds the replacement revocation tx -> Completed.
    let outcome3 = check_settlement_liveness(
        &client,
        &first_outpoint,
        &first_output,
        Bytes::new(),
        Some(5),
        &mut cursor,
    )
    .await
    .expect("tick 3 after cursor reset should recover and complete");
    assert_eq!(outcome3, SettlementCheckOutcome::Completed);
    assert!(cursor.is_none());
}

#[tokio::test]
async fn rpc_error_on_cached_after_cursor_clears_cursor_and_recovers() {
    struct FailOnAfterCursorClient {
        inner: FakeChainClient,
    }

    #[async_trait::async_trait]
    impl CkbChainClient for FailOnAfterCursorClient {
        async fn get_transaction(&self, hash: H256) -> Result<GetTxResponse, anyhow::Error> {
            self.inner.get_transaction(hash).await
        }
        async fn get_cells(
            &self,
            search_key: SearchKey,
            order: Order,
            limit: u32,
            after: Option<JsonBytes>,
        ) -> Result<Pagination<Cell>, anyhow::Error> {
            self.inner.get_cells(search_key, order, limit, after).await
        }
        async fn get_transactions(
            &self,
            search_key: SearchKey,
            order: Order,
            limit: u32,
            after: Option<JsonBytes>,
        ) -> Result<Pagination<Tx>, anyhow::Error> {
            if after.is_some() {
                return Err(anyhow::anyhow!("invalid indexer cursor"));
            }
            self.inner
                .get_transactions(search_key, order, limit, after)
                .await
        }
        async fn get_block_timestamp(
            &self,
            block_hash: fiber_types::Hash256,
        ) -> Result<Option<u64>, anyhow::Error> {
            self.inner.get_block_timestamp(block_hash).await
        }
        async fn get_shutdown_tx(
            &self,
            funding_lock_script: Script,
        ) -> Result<Option<crate::ckb::client::GetShutdownTxResponse>, anyhow::Error> {
            self.inner.get_shutdown_tx(funding_lock_script).await
        }
        async fn get_live_cell(
            &self,
            out_point: OutPoint,
            with_data: bool,
        ) -> Result<CellWithStatus, anyhow::Error> {
            self.inner.get_live_cell(out_point, with_data).await
        }
    }

    let prefix = [12u8; 36];
    let sw0 = make_sw(vec![], 0, 5_000);
    let first_lock = make_commitment_lock(&prefix, &sw0.to_witness(), 0x00);
    let first_output = make_cell(5_000, first_lock.clone());
    let first_outpoint = OutPoint::new([0xC1u8; 32].pack(), 0);
    let (_, unlock_local) = advance_sw(&sw0, 0xFF);
    let spend_tx = build_spend_tx(
        first_outpoint.clone(),
        None,
        make_settlement_witness(&sw0.to_witness(), &[unlock_local]),
    );

    let inner = FakeChainClient::default();
    inner.record_spend_at_block(first_lock, &spend_tx, 99, 0);
    let client = FailOnAfterCursorClient { inner };

    // Pre-seed a cursor with a poisoned `after_cursor` and a higher `created_block` (100).
    let mut cursor = Some(SettlementWalkCursor {
        initial_outpoint: first_outpoint.clone(),
        outpoint: first_outpoint.clone(),
        output: first_output.clone(),
        output_data: Bytes::new(),
        created_block: Some(100),
        after_cursor: Some(JsonBytes::from_vec(vec![0xDE, 0xAD])),
        hops_walked: 0,
    });

    // Tick 1 (same created_block=100): RPC rejects the stale after_cursor -> must clear after_cursor.
    let err = check_settlement_liveness(
        &client,
        &first_outpoint,
        &first_output,
        Bytes::new(),
        Some(100),
        &mut cursor,
    )
    .await
    .expect_err("stale cursor RPC error must fail closed");
    assert!(err.to_string().contains("invalid indexer cursor"));
    assert!(
        cursor.as_ref().is_some_and(|c| c.after_cursor.is_none()),
        "RPC error must clear after_cursor so subsequent ticks do not livelock"
    );

    // Tick 2 (first_tx reorged to earlier block 98): created_block refreshes to 98,
    // after_cursor is None, and the spend at block 99 is immediately found -> Completed.
    let outcome = check_settlement_liveness(
        &client,
        &first_outpoint,
        &first_output,
        Bytes::new(),
        Some(98),
        &mut cursor,
    )
    .await
    .expect("tick 2 should refresh created_block and recover without livelock");
    assert_eq!(outcome, SettlementCheckOutcome::Completed);
    assert!(cursor.is_none());
}

#[tokio::test]
async fn udt_zero_remaining_amount_two_hop_successor_stays_live_then_completes() {
    let prefix = [13u8; 36];
    let udt_type = Script::new_builder()
        .code_hash([0xAAu8; 32].pack())
        .args([0xBBu8; 32])
        .build();
    let sw0 = make_sw(vec![], 1_000, 0);
    let first_lock = make_commitment_lock(&prefix, &sw0.to_witness(), 0x00);
    let first_output = CellOutput::new_builder()
        .capacity(30_000u64)
        .lock(first_lock.clone())
        .type_(Some(udt_type.clone()).pack())
        .build();
    let first_data = Bytes::from(1_000u128.to_le_bytes().to_vec());
    let first_outpoint = OutPoint::new([0xD1u8; 32].pack(), 0);

    // Hop 1: remote unlocks all 1,000 UDT (`new_amount == 0`, `!two_parties_all_settled`) and
    // emits a valid 0-UDT successor `output[0]` carrying local's reserved CKB.
    let (sw1, unlock_remote) = advance_sw(&sw0, 0xFE);
    let step1_lock = make_commitment_lock(&prefix, &sw1.to_witness(), 0x01);
    let step1_output = CellOutput::new_builder()
        .capacity(18_000u64)
        .lock(step1_lock.clone())
        .type_(Some(udt_type).pack())
        .build();
    let step1_tx = ckb_types::packed::Transaction::default()
        .as_advanced_builder()
        .input(
            CellInput::new_builder()
                .previous_output(first_outpoint.clone())
                .build(),
        )
        .output(step1_output)
        .output_data(0u128.to_le_bytes().to_vec().pack())
        .witness(make_settlement_witness(&sw0.to_witness(), &[unlock_remote]).pack())
        .build();

    let client = FakeChainClient::default();
    let step1_outpoint = client.record_spend_at_block(first_lock, &step1_tx, 20, 0);
    client.set_live(step1_outpoint.clone());

    let mut cursor: Option<SettlementWalkCursor> = None;
    let outcome1 = check_settlement_liveness(
        &client,
        &first_outpoint,
        &first_output,
        first_data.clone(),
        Some(10),
        &mut cursor,
    )
    .await
    .expect("hop 1 should advance to live 0-UDT successor");
    match outcome1 {
        SettlementCheckOutcome::Live(c) => {
            assert_eq!(c.outpoint, step1_outpoint);
            assert_eq!(c.output_data.as_ref(), &0u128.to_le_bytes());
            assert_eq!(c.created_block, Some(20));
        }
        other => panic!("expected Live(step1_outpoint), got {other:?}"),
    }

    // Hop 2: local unlocks 0xFF (`two_parties_all_settled == true`) -> Completed.
    client.set_not_live(&step1_outpoint);
    let (_, unlock_local) = advance_sw(&sw1, 0xFF);
    let step2_tx = build_spend_tx(
        step1_outpoint,
        None,
        make_settlement_witness(&sw1.to_witness(), &[unlock_local]),
    );
    client.record_spend_at_block(step1_lock, &step2_tx, 25, 0);

    let outcome2 = check_settlement_liveness(
        &client,
        &first_outpoint,
        &first_output,
        first_data,
        Some(10),
        &mut cursor,
    )
    .await
    .expect("hop 2 should complete");
    assert_eq!(outcome2, SettlementCheckOutcome::Completed);
    assert!(cursor.is_none());
}

#[tokio::test]
async fn udt_zero_remaining_amount_htlc_unlock_with_fee_deducted_stays_live_then_completes() {
    let prefix = [14u8; 36];
    let udt_type = Script::new_builder()
        .code_hash([0xAAu8; 32].pack())
        .args([0xBBu8; 32])
        .build();
    // Both parties have 0 unsettled UDT balance and 100% of UDT (1,000) is locked in an HTLC,
    // while both parties still have reserved CKB in the commitment cell (36,200 shannons here).
    let sw0 = make_sw(vec![make_htlc(0x41, 1_000)], 0, 0);
    let first_lock = make_commitment_lock(&prefix, &sw0.to_witness(), 0x00);
    let first_output = CellOutput::new_builder()
        .capacity(36_200u64)
        .lock(first_lock.clone())
        .type_(Some(udt_type.clone()).pack())
        .build();
    let first_data = Bytes::from(1_000u128.to_le_bytes().to_vec());
    let first_outpoint = OutPoint::new([0xD2u8; 32].pack(), 0);

    let build_udt_spend_tx =
        |prev: OutPoint, next_output: CellOutput, udt_amount: u128, witness: Vec<u8>| {
            ckb_types::packed::Transaction::default()
                .as_advanced_builder()
                .input(CellInput::new_builder().previous_output(prev).build())
                .output(next_output)
                .output_data(udt_amount.to_le_bytes().to_vec().pack())
                .witness(witness.pack())
                .build()
        };

    // Hop 1: HTLC unlock (`!is_party_settlement`) drains UDT to 0 while deducting a small fee
    // (1,000 shannons) from the valid 0-UDT successor commitment cell.
    let (sw1, unlock_htlc) = advance_sw(&sw0, 0);
    let step1_lock = make_commitment_lock(&prefix, &sw1.to_witness(), 0x01);
    let step1_output = CellOutput::new_builder()
        .capacity(35_200u64)
        .lock(step1_lock.clone())
        .type_(Some(udt_type.clone()).pack())
        .build();
    let step1_tx = build_udt_spend_tx(
        first_outpoint.clone(),
        step1_output,
        0,
        make_settlement_witness(&sw0.to_witness(), &[unlock_htlc]),
    );

    let client = FakeChainClient::default();
    let step1_outpoint = client.record_spend_at_block(first_lock, &step1_tx, 20, 0);
    client.set_live(step1_outpoint.clone());

    let mut cursor: Option<SettlementWalkCursor> = None;
    let outcome1 = check_settlement_liveness(
        &client,
        &first_outpoint,
        &first_output,
        first_data.clone(),
        Some(10),
        &mut cursor,
    )
    .await
    .expect("hop 1 should track fee-deducted 0-UDT HTLC successor as live");
    match outcome1 {
        SettlementCheckOutcome::Live(c) => {
            assert_eq!(c.outpoint, step1_outpoint);
            assert_eq!(c.output_data.as_ref(), &0u128.to_le_bytes());
            assert_eq!(c.created_block, Some(20));
        }
        other => panic!("expected Live(step1_outpoint), got {other:?}"),
    }

    // Hop 2: first party settles 0xFE leaving 0-UDT successor for the second party.
    client.set_not_live(&step1_outpoint);
    let (sw2, unlock_remote) = advance_sw(&sw1, 0xFE);
    let step2_lock = make_commitment_lock(&prefix, &sw2.to_witness(), 0x01);
    let step2_output = CellOutput::new_builder()
        .capacity(18_000u64)
        .lock(step2_lock.clone())
        .type_(Some(udt_type).pack())
        .build();
    let step2_tx = build_udt_spend_tx(
        step1_outpoint,
        step2_output,
        0,
        make_settlement_witness(&sw1.to_witness(), &[unlock_remote]),
    );
    let step2_outpoint = client.record_spend_at_block(step1_lock, &step2_tx, 25, 0);

    // Hop 3: second party settles 0xFF (`two_parties_all_settled == true`) -> Completed.
    let (_, unlock_local) = advance_sw(&sw2, 0xFF);
    let step3_tx = build_spend_tx(
        step2_outpoint,
        None,
        make_settlement_witness(&sw2.to_witness(), &[unlock_local]),
    );
    client.record_spend_at_block(step2_lock, &step3_tx, 30, 0);

    let outcome3 = check_settlement_liveness(
        &client,
        &first_outpoint,
        &first_output,
        first_data,
        Some(10),
        &mut cursor,
    )
    .await
    .expect("hop 3 should complete");
    assert_eq!(outcome3, SettlementCheckOutcome::Completed);
    assert!(cursor.is_none());
}
