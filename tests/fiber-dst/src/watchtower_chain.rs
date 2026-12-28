//! In-memory CKB watchtower chain backend and settlement clock driver for Fiber DST.

use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock, RwLock};

use ckb_jsonrpc_types::{
    BlockNumber, CellWithStatus, HeaderView, JsonBytes, OutPoint as JsonOutPoint, OutputsValidator,
    Timestamp, Transaction as JsonTransaction, TransactionWithStatusResponse, Uint32,
};
use ckb_sdk::{
    constants::SIGHASH_TYPE_HASH,
    rpc::ckb_indexer::{
        Cell, CellType, Order, Pagination, ScriptType, SearchKey, SearchMode, Tx, TxWithCell,
        TxWithCells,
    },
    traits::{
        CellCollector, CellCollectorError, CellDepResolver, CellQueryOptions, HeaderDepResolver,
        LiveCell, TransactionDependencyError, TransactionDependencyProvider,
    },
    RpcError, Since, SinceType,
};
use ckb_types::{
    core::{
        tx_pool::TxStatus, Capacity, EpochNumberWithFraction, HeaderBuilder,
        HeaderView as ChainHeader, ScriptHashType, TransactionBuilder, TransactionView,
    },
    packed::{Byte32, CellDep, CellOutput, OutPoint, Script, Transaction},
    prelude::*,
    H256,
};
use fnn::ckb::{
    client::CkbChainClient,
    contracts::{get_cell_deps_sync, get_script_by_contract, Contract},
    signer::LocalSigner,
    tests::test_utils::{CellStatus, MockChainState, MockCkbChainClient, SimulatedChainDriver},
    SimulatedCkbActorBackend,
};
use fnn::fiber_types::{Hash256, Privkey};
use fnn::watchtower::WatchtowerChain;

use crate::chain_fault::{ChainEndpoint, SimulatedChainAccess};
use crate::tx_mutator::OnChainTxMutator;

const BLOCK_MS: u64 = 5;
const BLOCKS_PER_EPOCH: u64 = 10;
const FEE_CELL_CAPACITY: u64 = 10_000 * 100_000_000;

/// Tracks all ever-observed competing spend transactions per input `OutPoint` so reorg
/// primitives can switch deterministically between arbitrary legal competing spends
/// (e.g., cooperative close <-> force-close commitment, or commitment A_{k+1} <-> A_k).
#[derive(Debug, Default)]
pub(crate) struct CompetingSpendGraph {
    by_outpoint: std::collections::BTreeMap<OutPoint, std::collections::BTreeSet<Hash256>>,
    txs: std::collections::BTreeMap<Hash256, TransactionView>,
}

impl CompetingSpendGraph {
    pub(crate) fn record(&mut self, tx: &TransactionView) {
        let tx_hash: Hash256 = tx.hash().into();
        for input in tx.inputs() {
            self.by_outpoint
                .entry(input.previous_output())
                .or_default()
                .insert(tx_hash);
        }
        self.txs.entry(tx_hash).or_insert_with(|| tx.clone());
    }

    pub(crate) fn spends_for(&self, outpoint: &OutPoint) -> Vec<Hash256> {
        self.by_outpoint
            .get(outpoint)
            .map(|set| set.iter().copied().collect())
            .unwrap_or_default()
    }

    pub(crate) fn tx(&self, hash: Hash256) -> Option<TransactionView> {
        self.txs.get(&hash).cloned()
    }
}

/// Shared virtual-clock and indexer implementation injected into `MockChainState`.
#[derive(Debug, Default)]
pub(crate) struct SimulatedChainClock {
    settlement_epoch_ms: OnceLock<u64>,
    monotonic_state: std::sync::Mutex<Option<(u64, u64)>>,
    watchtower_headers: RwLock<HashMap<H256, u64>>,
    competing_spends: RwLock<CompetingSpendGraph>,
}

impl SimulatedChainClock {
    fn monotonic_chain_ms(&self) -> u64 {
        let raw = crate::scenario::unskewed_virtual_time_ms();
        let mut guard = self
            .monotonic_state
            .lock()
            .expect("simulated chain clock mutex");
        match *guard {
            None => {
                *guard = Some((raw, raw));
                raw
            }
            Some((last_raw, chain_ms)) => {
                let next_chain_ms = if raw > last_raw {
                    chain_ms.saturating_add(raw - last_raw)
                } else {
                    // Backward NTP step on the global virtual clock must never freeze
                    // CKB block production on subsequent forward Turmoil ticks.
                    chain_ms
                };
                *guard = Some((raw, next_chain_ms));
                next_chain_ms
            }
        }
    }

    pub(crate) fn activate(&self) {
        self.settlement_epoch_ms
            .get_or_init(|| self.monotonic_chain_ms());
    }

    pub(crate) fn record_competing_spend(&self, tx: &TransactionView) {
        self.competing_spends.write().unwrap().record(tx);
    }

    pub(crate) fn competing_spends_for(&self, outpoint: &OutPoint) -> Vec<Hash256> {
        self.competing_spends.read().unwrap().spends_for(outpoint)
    }

    pub(crate) fn competing_spend_tx(&self, hash: Hash256) -> Option<TransactionView> {
        self.competing_spends.read().unwrap().tx(hash)
    }

    fn header(&self, number: u64) -> ChainHeader {
        let timestamp = *self
            .settlement_epoch_ms
            .get()
            .expect("settlement chain clock")
            + number * BLOCK_MS;
        let raw_epoch = number / BLOCKS_PER_EPOCH;
        // Above 100_000 epochs (5_000s), step 1 epoch per 500ms instead of 50ms:
        // - Keeps all normal runs (<5_000s) bit-for-bit identical;
        // - Guarantees a +1_000ms advance_clock_past() always crosses >= 2 full epochs;
        // - Extends virtual-clock headroom to ~96 days before CKB's 24-bit epoch limit.
        let epoch_number = if raw_epoch <= 100_000 {
            raw_epoch
        } else {
            100_000 + (raw_epoch - 100_000) / 10
        };
        let epoch =
            EpochNumberWithFraction::new(epoch_number, number % BLOCKS_PER_EPOCH, BLOCKS_PER_EPOCH);
        HeaderBuilder::default()
            .number(number)
            .timestamp(timestamp)
            .epoch(epoch.full_value())
            .build()
    }

    fn tip(&self) -> ChainHeader {
        let elapsed = self.monotonic_chain_ms().saturating_sub(
            *self
                .settlement_epoch_ms
                .get()
                .expect("settlement chain clock"),
        );
        self.header(elapsed / BLOCK_MS)
    }

    pub(crate) fn verify_inputs_maturity(
        &self,
        state: &MockChainState,
        inputs: &[ckb_types::packed::CellInput],
    ) -> anyhow::Result<()> {
        if inputs.is_empty() {
            return Ok(());
        }
        if !self.is_active() {
            let any_nonzero_since = inputs
                .iter()
                .any(|input| Unpack::<u64>::unpack(&input.since()) != 0);
            if !any_nonzero_since {
                for input in inputs {
                    anyhow::ensure!(
                        confirmed_cell(state, &input.previous_output()).is_some(),
                        "unknown simulated input {}",
                        input.previous_output()
                    );
                }
                return Ok(());
            }
            self.activate();
        }
        let tip = self.tip();
        for input in inputs {
            let cell = confirmed_cell(state, &input.previous_output()).ok_or_else(|| {
                anyhow::anyhow!("unknown simulated input {}", input.previous_output())
            })?;
            let since = Since::from_raw_value(input.since().unpack());
            anyhow::ensure!(since.flags_is_valid(), "invalid since flags");
            let (metric, value) = since
                .extract_metric()
                .ok_or_else(|| anyhow::anyhow!("invalid since metric"))?;
            let base = self.header(if since.is_relative() {
                cell.block_number
            } else {
                0
            });
            let mature = match metric {
                SinceType::BlockNumber => tip.number() >= base.number().saturating_add(value),
                SinceType::EpochNumberWithFraction => {
                    let epoch = EpochNumberWithFraction::from_full_value(value).to_rational();
                    tip.epoch().to_rational()
                        >= if since.is_relative() {
                            base.epoch().to_rational() + epoch
                        } else {
                            epoch
                        }
                }
                SinceType::Timestamp => {
                    tip.timestamp()
                        >= value
                            .saturating_mul(1000)
                            .saturating_add(if since.is_relative() {
                                base.timestamp()
                            } else {
                                0
                            })
                }
            };
            anyhow::ensure!(mature, "simulated transaction has an immature input");
        }
        Ok(())
    }
}

impl SimulatedChainDriver for SimulatedChainClock {
    fn is_active(&self) -> bool {
        self.settlement_epoch_ms.get().is_some()
    }

    fn validate_spend(&self, state: &MockChainState, tx: &TransactionView) -> anyhow::Result<()> {
        anyhow::ensure!(
            !tx.inputs().is_empty(),
            "simulated transaction must have at least one input"
        );
        anyhow::ensure!(
            tx.outputs().len() == tx.outputs_data().len(),
            "simulated transaction outputs length ({}) != outputs_data length ({})",
            tx.outputs().len(),
            tx.outputs_data().len(),
        );
        let inputs: Vec<_> = tx.inputs().into_iter().collect();
        self.verify_inputs_maturity(state, &inputs)?;
        let mut total_inputs = 0u128;
        let mut input_lock_hashes = std::collections::BTreeSet::new();
        let mut input_udt: std::collections::BTreeMap<[u8; 32], u128> =
            std::collections::BTreeMap::new();
        for input in &inputs {
            let cell = confirmed_cell(state, &input.previous_output()).ok_or_else(|| {
                anyhow::anyhow!("unknown simulated input {}", input.previous_output())
            })?;
            total_inputs += u128::from(Unpack::<u64>::unpack(&cell.output.capacity()));
            let lock_hash: [u8; 32] = cell.output.lock().calc_script_hash().unpack();
            input_lock_hashes.insert(lock_hash);
            if let Some(type_script) = cell.output.type_().to_opt() {
                if cell.output_data.len() >= 16 {
                    let amount = u128::from_le_bytes(
                        cell.output_data[..16]
                            .try_into()
                            .expect("16-byte UDT amount"),
                    );
                    let type_hash: [u8; 32] = type_script.calc_script_hash().unpack();
                    let entry = input_udt.entry(type_hash).or_insert(0);
                    *entry = entry.checked_add(amount).ok_or_else(|| {
                        anyhow::anyhow!(
                            "simulated transaction input UDT 0x{} amount overflow",
                            hex::encode(type_hash)
                        )
                    })?;
                }
            }
        }
        let mut total_outputs = 0u128;
        let mut output_udt: std::collections::BTreeMap<[u8; 32], (u128, Option<[u8; 32]>)> =
            std::collections::BTreeMap::new();
        let mut short_type_outputs: Vec<(usize, [u8; 32], usize)> = Vec::new();
        for (idx, (output, data)) in tx
            .outputs()
            .into_iter()
            .zip(tx.outputs_data())
            .enumerate()
        {
            let cap: u64 = Unpack::<u64>::unpack(&output.capacity());
            let data_bytes = data.raw_data();
            let occupied = output
                .occupied_capacity(ckb_types::core::Capacity::bytes(data_bytes.len())?)?
                .as_u64();
            anyhow::ensure!(
                cap >= occupied,
                "simulated output[{idx}] capacity ({cap}) is below occupied_capacity ({occupied})"
            );
            total_outputs = total_outputs.saturating_add(u128::from(cap));
            if let Some(type_script) = output.type_().to_opt() {
                let type_hash: [u8; 32] = type_script.calc_script_hash().unpack();
                if data_bytes.len() >= 16 {
                    let amount = u128::from_le_bytes(
                        data_bytes[..16].try_into().expect("16-byte UDT amount"),
                    );
                    let owner_lock_hash: Option<[u8; 32]> = type_script
                        .args()
                        .raw_data()
                        .get(..32)
                        .and_then(|slice| slice.try_into().ok());
                    let entry = output_udt.entry(type_hash).or_insert((0, owner_lock_hash));
                    entry.0 = entry.0.checked_add(amount).ok_or_else(|| {
                        anyhow::anyhow!(
                            "simulated transaction output UDT 0x{} amount overflow",
                            hex::encode(type_hash)
                        )
                    })?;
                } else {
                    short_type_outputs.push((idx, type_hash, data_bytes.len()));
                }
            }
        }
        for (idx, type_hash, len) in short_type_outputs {
            if input_udt.contains_key(&type_hash) || output_udt.contains_key(&type_hash) {
                anyhow::bail!(
                    "simulated output[{idx}] has truncated UDT data ({len} < 16 bytes) for type 0x{}",
                    hex::encode(type_hash)
                );
            }
        }
        anyhow::ensure!(
            total_outputs <= total_inputs,
            "simulated transaction creates capacity"
        );
        for (type_hash, (out_amount, owner_lock_hash)) in output_udt {
            let is_owner_mode = owner_lock_hash
                .is_some_and(|owner| input_lock_hashes.contains(&owner));
            if !is_owner_mode {
                let in_amount = input_udt.get(&type_hash).copied().unwrap_or(0);
                anyhow::ensure!(
                    out_amount <= in_amount,
                    "simulated transaction inflates UDT 0x{} (out={out_amount} > in={in_amount})",
                    hex::encode(type_hash)
                );
            }
        }
        // Record every valid spend passing through MockChainState (node, watchtower, or driver)
        // so CompetingSpendGraph captures all real competing spends automatically.
        self.record_competing_spend(tx);
        Ok(())
    }

    fn current_tip(&self, _state: &MockChainState) -> ChainHeader {
        self.tip()
    }

    fn query_cells(
        &self,
        state: &MockChainState,
        key: &SearchKey,
        order: Order,
        limit: u32,
        after: Option<JsonBytes>,
        visible_tip: Option<u64>,
    ) -> Pagination<Cell> {
        simulated_cells(state, key, order, limit, after, visible_tip)
    }

    fn query_transactions(
        &self,
        state: &MockChainState,
        key: &SearchKey,
        order: Order,
        limit: u32,
        after: Option<JsonBytes>,
        visible_tip: Option<u64>,
    ) -> Pagination<Tx> {
        simulated_transactions(state, key, order, limit, after, visible_tip)
    }
}

#[derive(Clone)]
pub(crate) struct SimulatedWatchtowerChain {
    state: Arc<RwLock<MockChainState>>,
    clock: Arc<SimulatedChainClock>,
    access: SimulatedChainAccess,
    signer: LocalSigner,
    signer_privkey: Privkey,
    tx_mutator: OnChainTxMutator,
    can_submit: bool,
    stage_next_tx: Arc<std::sync::atomic::AtomicBool>,
}

impl SimulatedWatchtowerChain {
    pub(crate) fn new(
        state: Arc<RwLock<MockChainState>>,
        clock: Arc<SimulatedChainClock>,
        access: SimulatedChainAccess,
        key: Privkey,
        tx_mutator: OnChainTxMutator,
        can_submit: bool,
        stage_next_tx: Arc<std::sync::atomic::AtomicBool>,
    ) -> anyhow::Result<Self> {
        let signer_privkey = key.clone();
        let signer = LocalSigner::new(key.into());
        if can_submit {
            let lock = get_script_by_contract(Contract::Secp256k1Lock, signer.pubkey_hash());
            let genesis = TransactionBuilder::default()
                .output(
                    CellOutput::new_builder()
                        .capacity(FEE_CELL_CAPACITY)
                        .lock(lock)
                        .build(),
                )
                .output_data(ckb_types::packed::Bytes::default())
                .build();
            let mut chain = state.write().unwrap();
            clock.activate();
            chain.mint_genesis_tx(genesis);
        }
        Ok(Self {
            state,
            clock,
            access,
            signer,
            signer_privkey,
            tx_mutator,
            can_submit,
            stage_next_tx,
        })
    }

    async fn before(&self, request: &'static str) -> Result<(), RpcError> {
        self.access
            .before(ChainEndpoint::Watchtower, request)
            .await
            .map_err(RpcError::Other)
    }
    pub(crate) fn signer(&self) -> LocalSigner {
        self.signer.clone()
    }
}

fn confirmed_transactions(
    state: &MockChainState,
) -> impl Iterator<Item = (u64, u32, &TransactionView)> {
    state.txs.values().filter_map(|record| {
        let TxStatus::Committed(block, _, index) = record.tx_status else {
            return None;
        };
        Some((block, index, record.transaction.as_ref()?))
    })
}

fn confirmed_cell(state: &MockChainState, outpoint: &OutPoint) -> Option<LiveCell> {
    let record = state.txs.get(&Hash256::from(outpoint.tx_hash()))?;
    let TxStatus::Committed(block_number, _, tx_index) = record.tx_status else {
        return None;
    };
    let index: u32 = outpoint.index().unpack();
    let tx = record.transaction.as_ref()?;
    Some(LiveCell {
        output: tx.outputs().get(index as usize)?,
        output_data: tx.outputs_data().get(index as usize)?.raw_data(),
        out_point: outpoint.clone(),
        block_number,
        tx_index,
    })
}

pub(crate) fn live_cells(state: &MockChainState) -> Vec<LiveCell> {
    let mut cells: Vec<_> = confirmed_transactions(state)
        .flat_map(|(_, _, tx)| tx.output_pts())
        .filter(|outpoint| !state.cell_status.contains_key(outpoint))
        .filter_map(|outpoint| confirmed_cell(state, &outpoint))
        .collect();
    cells.sort_by_key(|cell| (cell.block_number, cell.tx_index, cell.out_point.clone()));
    cells
}

fn cell_spent_by_block(state: &MockChainState, outpoint: &OutPoint, visible_tip: u64) -> bool {
    confirmed_transactions(state)
        .any(|(block, _, tx)| block <= visible_tip && tx.input_pts_iter().any(|pt| pt == *outpoint))
}

fn live_cells_as_of(state: &MockChainState, visible_tip: u64) -> Vec<LiveCell> {
    let spent_by_tip: std::collections::HashSet<OutPoint> = confirmed_transactions(state)
        .filter(|(block, _, _)| *block <= visible_tip)
        .flat_map(|(_, _, tx)| tx.input_pts_iter())
        .collect();
    let mut cells: Vec<_> = confirmed_transactions(state)
        .filter(|(block, _, _)| *block <= visible_tip)
        .flat_map(|(_, _, tx)| tx.output_pts())
        .filter(|outpoint| !spent_by_tip.contains(outpoint))
        .filter_map(|outpoint| confirmed_cell(state, &outpoint))
        .collect();
    cells.sort_by_key(|cell| (cell.block_number, cell.tx_index, cell.out_point.clone()));
    cells
}

fn simulated_cells(
    state: &MockChainState,
    key: &SearchKey,
    order: Order,
    limit: u32,
    after: Option<JsonBytes>,
    visible_tip: Option<u64>,
) -> Pagination<Cell> {
    let cells = match visible_tip {
        Some(vtip) => live_cells_as_of(state, vtip),
        None => live_cells(state),
    }
    .into_iter()
        .filter(|cell| matches_block(key, cell.block_number) && matches_script(key, &cell.output))
        .map(|cell| Cell {
            output: cell.output.into(),
            output_data: key
                .with_data
                .unwrap_or(true)
                .then(|| JsonBytes::from_bytes(cell.output_data)),
            out_point: cell.out_point.into(),
            block_number: cell.block_number.into(),
            tx_index: cell.tx_index.into(),
        })
        .collect();
    page(cells, order, limit, after)
}

pub(crate) fn simulated_transactions(
    state: &MockChainState,
    key: &SearchKey,
    order: Order,
    limit: u32,
    after: Option<JsonBytes>,
    visible_tip: Option<u64>,
) -> Pagination<Tx> {
    let mut transactions: Vec<_> = confirmed_transactions(state)
        .filter(|(block, _, _)| visible_tip.is_none_or(|vtip| *block <= vtip))
        .collect();
    transactions.sort_by_key(|(block, index, tx)| (*block, *index, tx.hash()));
    let mut entries = Vec::new();
    for (block, index, tx) in transactions {
        if !matches_block(key, block) {
            continue;
        }
        let mut matches = Vec::new();
        for (i, input) in tx.input_pts_iter().enumerate() {
            if confirmed_cell(state, &input).is_some_and(|cell| matches_script(key, &cell.output)) {
                matches.push((CellType::Input, Uint32::from(i as u32)));
            }
        }
        for (i, output) in tx.outputs().into_iter().enumerate() {
            if matches_script(key, &output) {
                matches.push((CellType::Output, Uint32::from(i as u32)));
            }
        }
        if matches.is_empty() {
            continue;
        }
        if key.group_by_transaction.unwrap_or_default() {
            entries.push(Tx::Grouped(TxWithCells {
                tx_hash: tx.hash().into(),
                block_number: block.into(),
                tx_index: index.into(),
                cells: matches,
            }));
        } else {
            entries.extend(matches.into_iter().map(|(io_type, io_index)| {
                Tx::Ungrouped(TxWithCell {
                    tx_hash: tx.hash().into(),
                    block_number: block.into(),
                    tx_index: index.into(),
                    io_type,
                    io_index,
                })
            }));
        }
    }
    page(entries, order, limit, after)
}

fn matches_block(key: &SearchKey, block: u64) -> bool {
    key.filter
        .as_ref()
        .and_then(|filter| filter.block_range)
        .is_none_or(|[start, end]| (start.value()..end.value()).contains(&block))
}

fn matches_script(key: &SearchKey, output: &CellOutput) -> bool {
    let script: Script = key.script.clone().into();
    let actual = match key.script_type {
        ScriptType::Lock => output.lock(),
        ScriptType::Type => match output.type_().to_opt() {
            Some(script) => script,
            None => return false,
        },
    };
    if actual.code_hash() != script.code_hash() || actual.hash_type() != script.hash_type() {
        return false;
    }
    let args = script.args().raw_data();
    let actual_args = actual.args().raw_data();
    match key
        .script_search_mode
        .as_ref()
        .unwrap_or(&SearchMode::Prefix)
    {
        SearchMode::Exact => actual_args == args,
        SearchMode::Prefix => actual_args.starts_with(&args),
        SearchMode::Partial => {
            args.is_empty()
                || actual_args
                    .windows(args.len())
                    .any(|slice| slice == args.as_ref())
        }
    }
}

fn page<T>(
    mut entries: Vec<T>,
    order: Order,
    limit: u32,
    after: Option<JsonBytes>,
) -> Pagination<T> {
    if matches!(order, Order::Desc) {
        entries.reverse();
    }
    let start = after
        .as_ref()
        .and_then(|cursor| cursor.as_bytes().try_into().ok())
        .map_or(0, u64::from_le_bytes);
    let objects: Vec<_> = entries
        .into_iter()
        .skip(start as usize)
        .take(limit as usize)
        .collect();
    let next = start + objects.len() as u64;
    Pagination {
        objects,
        last_cursor: JsonBytes::from_vec(next.to_le_bytes().to_vec()),
    }
}

#[async_trait::async_trait]
impl WatchtowerChain for SimulatedWatchtowerChain {
    fn can_submit(&self) -> bool {
        self.can_submit
    }

    fn cell_collector(&self) -> Box<dyn CellCollector + Send> {
        Box::new(SimulatedFeeCollector {
            state: self.state.clone(),
            clock: self.clock.clone(),
            access: self.access.clone(),
            locked: BTreeSet::new(),
        })
    }
    async fn get_transaction(
        &self,
        hash: H256,
    ) -> Result<Option<TransactionWithStatusResponse>, RpcError> {
        self.before("get_transaction").await?;
        let lag = self.access.indexer_lag_blocks();
        let visible_tip = (lag > 0).then(|| self.clock.tip().number().saturating_sub(lag));
        Ok(self
            .state
            .read()
            .unwrap()
            .txs
            .get(&Hash256::from(hash))
            .and_then(|record| {
                let tx_status = match &record.tx_status {
                    TxStatus::Committed(block, block_hash, index) => {
                        if visible_tip.is_some_and(|tip_num| *block > tip_num) {
                            return None;
                        }
                        ckb_jsonrpc_types::TxStatus::committed(
                            (*block).into(),
                            block_hash.clone(),
                            (*index).into(),
                        )
                    }
                    TxStatus::Pending => ckb_jsonrpc_types::TxStatus::pending(),
                    TxStatus::Proposed => ckb_jsonrpc_types::TxStatus::proposed(),
                    TxStatus::Rejected(reason) => {
                        ckb_jsonrpc_types::TxStatus::rejected(reason.clone())
                    }
                    TxStatus::Unknown => return None,
                };
                Some(TransactionWithStatusResponse {
                    transaction: record.transaction.clone().map(|tx| {
                        ckb_jsonrpc_types::ResponseFormat::json(
                            ckb_jsonrpc_types::TransactionView::from(tx),
                        )
                    }),
                    tx_status,
                    cycles: None,
                    time_added_to_pool: None,
                    fee: None,
                    min_replace_fee: None,
                })
            }))
    }

    async fn get_tip_header(&self) -> Result<HeaderView, RpcError> {
        self.before("get_tip_header").await?;
        let lag = self.access.indexer_lag_blocks();
        let tip = if lag > 0 {
            let current_num = self.clock.tip().number();
            self.clock.header(current_num.saturating_sub(lag))
        } else {
            self.clock.tip()
        };
        self.clock
            .watchtower_headers
            .write()
            .unwrap()
            .insert(tip.hash().into(), tip.timestamp());
        Ok(tip.into())
    }

    async fn get_header_by_number(
        &self,
        number: BlockNumber,
    ) -> Result<Option<HeaderView>, RpcError> {
        self.before("get_header_by_number").await?;
        let lag = self.access.indexer_lag_blocks();
        if lag > 0 {
            let visible_tip = self.clock.tip().number().saturating_sub(lag);
            if number.value() > visible_tip {
                return Ok(None);
            }
        }
        Ok(Some(self.clock.header(number.value()).into()))
    }

    async fn get_block_median_time(&self, hash: H256) -> Result<Option<Timestamp>, RpcError> {
        self.before("get_block_median_time").await?;
        // The tip query and median-time query may be separated by an injected delay.
        Ok(self
            .clock
            .watchtower_headers
            .read()
            .unwrap()
            .get(&hash)
            .copied()
            .map(Into::into))
    }

    async fn get_live_cell(
        &self,
        outpoint: JsonOutPoint,
        _: bool,
    ) -> Result<CellWithStatus, RpcError> {
        self.before("get_live_cell").await?;
        let state = self.state.read().unwrap();
        let outpoint: OutPoint = outpoint.into();
        let lag = self.access.indexer_lag_blocks();
        let status = if lag > 0 {
            let visible_tip = self.clock.tip().number().saturating_sub(lag);
            if confirmed_cell(&state, &outpoint)
                .is_some_and(|cell| cell.block_number <= visible_tip)
                && !cell_spent_by_block(&state, &outpoint, visible_tip)
            {
                "live"
            } else {
                "unknown"
            }
        } else if state.cell_status.get(&outpoint) == Some(&CellStatus::Consumed) {
            // Real CKB `get_live_cell` returns "unknown" for both spent and nonexistent cells.
            "unknown"
        } else if confirmed_cell(&state, &outpoint).is_some() {
            "live"
        } else {
            "unknown"
        };
        Ok(CellWithStatus {
            cell: None,
            block_hash: None,
            status: status.to_owned(),
        })
    }

    async fn get_cells(
        &self,
        key: SearchKey,
        order: Order,
        limit: Uint32,
        after: Option<JsonBytes>,
    ) -> Result<Pagination<Cell>, RpcError> {
        self.before("get_cells").await?;
        let lag = self.access.indexer_lag_blocks();
        let visible_tip = (lag > 0).then(|| self.clock.tip().number().saturating_sub(lag));
        Ok(simulated_cells(
            &self.state.read().unwrap(),
            &key,
            order,
            limit.value(),
            after,
            visible_tip,
        ))
    }

    async fn get_transactions(
        &self,
        key: SearchKey,
        order: Order,
        limit: Uint32,
        after: Option<JsonBytes>,
    ) -> Result<Pagination<Tx>, RpcError> {
        self.before("get_transactions").await?;
        let mut effective_limit = limit.value();
        if after.is_some() {
            self.before("get_transactions_next_page").await?;
        } else if self
            .access
            .has_targeted_fault(ChainEndpoint::Watchtower, "get_transactions_next_page")
        {
            // Force a multi-page cursor so WatchtowerActor genuinely enters its second-page
            // pagination loop and hits the targeted mid-pagination RPC fault (a1550c68).
            effective_limit = 1;
        }
        let lag = self.access.indexer_lag_blocks();
        let visible_tip = (lag > 0).then(|| self.clock.tip().number().saturating_sub(lag));
        Ok(simulated_transactions(
            &self.state.read().unwrap(),
            &key,
            order,
            effective_limit,
            after,
            visible_tip,
        ))
    }

    async fn send_transaction(
        &self,
        tx: JsonTransaction,
        _: Option<OutputsValidator>,
    ) -> Result<H256, RpcError> {
        if !self.can_submit {
            return Err(RpcError::Other(anyhow::anyhow!(
                "read-only watchtower cannot submit transactions"
            )));
        }
        self.before("send_transaction").await?;
        let tx: Transaction = tx.into();
        let tx = tx.into_view();
        if self
            .stage_next_tx
            .swap(false, std::sync::atomic::Ordering::AcqRel)
        {
            self.clock.activate();
            let hash = tx.hash();
            self.state.write().unwrap().stage_pending_tx(tx);
            return Ok(hash.into());
        }
        let committed = self
            .tx_mutator
            .submit_with_mutation(
                &mut self.state.write().unwrap(),
                tx,
                Some(&self.signer_privkey),
            )
            .map_err(map_submit_error_301)?;
        Ok(committed.hash().into())
    }
}

fn map_submit_error_301(err: RpcError) -> RpcError {
    let msg = err.to_string();
    let lower = msg.to_ascii_lowercase();
    if lower.contains("already consumed")
        || lower.contains("already spent")
        || lower.contains("unknown")
    {
        let rpc_err = serde_json::from_value(serde_json::json!({
            "code": -301,
            "message": format!("TransactionFailedToResolve: {msg}"),
        }))
        .expect("valid jsonrpc Error");
        RpcError::Rpc(rpc_err)
    } else {
        err
    }
}

#[derive(Clone)]
struct SimulatedFeeCollector {
    state: Arc<RwLock<MockChainState>>,
    clock: Arc<SimulatedChainClock>,
    access: SimulatedChainAccess,
    locked: BTreeSet<OutPoint>,
}

#[async_trait::async_trait]
impl CellCollector for SimulatedFeeCollector {
    async fn collect_live_cells_async(
        &mut self,
        query: &CellQueryOptions,
        apply: bool,
    ) -> Result<(Vec<LiveCell>, u64), CellCollectorError> {
        self.collect_live_cells(query, apply)
    }

    fn collect_live_cells(
        &mut self,
        query: &CellQueryOptions,
        apply: bool,
    ) -> Result<(Vec<LiveCell>, u64), CellCollectorError> {
        let mut selected = Vec::new();
        let mut capacity = 0u64;
        let lag = self.access.indexer_lag_blocks();
        let state = self.state.read().unwrap();
        let candidates = if lag > 0 {
            let visible_tip = self.clock.tip().number().saturating_sub(lag);
            live_cells_as_of(&state, visible_tip)
        } else {
            live_cells(&state)
        };
        for cell in candidates {
            if self.locked.contains(&cell.out_point) || !query.match_cell(&cell, u64::MAX) {
                continue;
            }
            capacity = capacity.saturating_add(cell.output.capacity().unpack());
            selected.push(cell);
            if capacity >= query.min_total_capacity {
                break;
            }
        }
        if apply {
            self.locked
                .extend(selected.iter().map(|cell| cell.out_point.clone()));
        }
        Ok((selected, capacity))
    }

    fn lock_cell(&mut self, out_point: OutPoint, _: u64) -> Result<(), CellCollectorError> {
        self.locked.insert(out_point);
        Ok(())
    }

    fn apply_tx(&mut self, tx: Transaction, _: u64) -> Result<(), CellCollectorError> {
        self.locked.extend(tx.into_view().input_pts_iter());
        Ok(())
    }

    fn reset(&mut self) {
        self.locked.clear();
    }
}

/// Deterministic in-memory [`CellDepResolver`] backed by `SIMULATION_MOCK_CONTEXT`.
#[derive(Clone, Debug, Default)]
pub(crate) struct SimulatedCellDepResolver;

impl CellDepResolver for SimulatedCellDepResolver {
    fn resolve(&self, script: &Script) -> Option<CellDep> {
        if script.code_hash() == SIGHASH_TYPE_HASH.pack()
            && script.hash_type() == ScriptHashType::Type.into()
        {
            return get_cell_deps_sync(vec![Contract::Secp256k1Lock], &None)
                .ok()
                .and_then(|deps| deps.get(0));
        }
        for contract in [
            Contract::FundingLock,
            Contract::CommitmentLock,
            Contract::SimpleUDT,
            Contract::CkbAuth,
        ] {
            let default = get_script_by_contract(contract, &[]);
            if script.code_hash() == default.code_hash()
                && script.hash_type() == default.hash_type()
            {
                return get_cell_deps_sync(vec![contract], &None)
                    .ok()
                    .and_then(|deps| deps.get(0));
            }
        }
        None
    }
}

/// Deterministic in-memory [`HeaderDepResolver`] backed by `MockChainState` + `SimulatedChainClock`.
#[derive(Clone)]
pub(crate) struct SimulatedHeaderDepResolver {
    state: Arc<RwLock<MockChainState>>,
    clock: Arc<SimulatedChainClock>,
    access: SimulatedChainAccess,
}

#[async_trait::async_trait]
impl HeaderDepResolver for SimulatedHeaderDepResolver {
    async fn resolve_by_tx_async(
        &self,
        tx_hash: &Byte32,
    ) -> Result<Option<ChainHeader>, anyhow::Error> {
        self.resolve_by_tx(tx_hash)
    }

    async fn resolve_by_number_async(
        &self,
        number: u64,
    ) -> Result<Option<ChainHeader>, anyhow::Error> {
        self.resolve_by_number(number)
    }

    fn resolve_by_tx(&self, tx_hash: &Byte32) -> Result<Option<ChainHeader>, anyhow::Error> {
        let lag = self.access.indexer_lag_blocks();
        let visible_tip = (lag > 0).then(|| self.clock.tip().number().saturating_sub(lag));
        let state = self.state.read().unwrap();
        let hash: Hash256 = tx_hash.clone().into();
        let Some(record) = state.txs.get(&hash) else {
            return Ok(None);
        };
        match record.tx_status {
            TxStatus::Committed(number, _, _) => {
                if visible_tip.is_some_and(|vtip| number > vtip) {
                    Ok(None)
                } else {
                    Ok(Some(self.clock.header(number)))
                }
            }
            _ => Ok(None),
        }
    }

    fn resolve_by_number(&self, number: u64) -> Result<Option<ChainHeader>, anyhow::Error> {
        let lag = self.access.indexer_lag_blocks();
        if lag > 0 && number > self.clock.tip().number().saturating_sub(lag) {
            return Ok(None);
        }
        Ok(Some(self.clock.header(number)))
    }
}

/// Deterministic in-memory [`TransactionDependencyProvider`] backed by `MockChainState`.
#[derive(Clone)]
pub(crate) struct SimulatedTxDepProvider {
    state: Arc<RwLock<MockChainState>>,
    clock: Arc<SimulatedChainClock>,
    access: SimulatedChainAccess,
}

#[async_trait::async_trait]
impl TransactionDependencyProvider for SimulatedTxDepProvider {
    async fn get_transaction_async(
        &self,
        tx_hash: &Byte32,
    ) -> Result<TransactionView, TransactionDependencyError> {
        self.get_transaction(tx_hash)
    }

    async fn get_cell_async(
        &self,
        out_point: &OutPoint,
    ) -> Result<CellOutput, TransactionDependencyError> {
        self.get_cell(out_point)
    }

    async fn get_cell_data_async(
        &self,
        out_point: &OutPoint,
    ) -> Result<ckb_types::bytes::Bytes, TransactionDependencyError> {
        self.get_cell_data(out_point)
    }

    async fn get_header_async(
        &self,
        block_hash: &Byte32,
    ) -> Result<ChainHeader, TransactionDependencyError> {
        self.get_header(block_hash)
    }

    async fn get_block_extension_async(
        &self,
        block_hash: &Byte32,
    ) -> Result<Option<ckb_types::packed::Bytes>, TransactionDependencyError> {
        self.get_block_extension(block_hash)
    }

    fn get_transaction(
        &self,
        tx_hash: &Byte32,
    ) -> Result<TransactionView, TransactionDependencyError> {
        let lag = self.access.indexer_lag_blocks();
        let visible_tip = (lag > 0).then(|| self.clock.tip().number().saturating_sub(lag));
        let state = self.state.read().unwrap();
        let hash: Hash256 = tx_hash.clone().into();
        state
            .txs
            .get(&hash)
            .filter(|resp| {
                !matches!(
                    resp.tx_status,
                    TxStatus::Committed(block, _, _) if visible_tip.is_some_and(|vtip| block > vtip)
                )
            })
            .and_then(|resp| resp.transaction.clone())
            .ok_or_else(|| TransactionDependencyError::NotFound(format!("tx {hash}")))
    }

    fn get_cell(&self, out_point: &OutPoint) -> Result<CellOutput, TransactionDependencyError> {
        let lag = self.access.indexer_lag_blocks();
        let visible_tip = (lag > 0).then(|| self.clock.tip().number().saturating_sub(lag));
        let state = self.state.read().unwrap();
        let hash: Hash256 = out_point.tx_hash().into();
        let idx: u32 = out_point.index().unpack();
        state
            .txs
            .get(&hash)
            .filter(|resp| {
                !matches!(
                    resp.tx_status,
                    TxStatus::Committed(block, _, _) if visible_tip.is_some_and(|vtip| block > vtip)
                )
            })
            .and_then(|resp| resp.transaction.as_ref())
            .and_then(|tx| tx.outputs().get(idx as usize))
            .ok_or_else(|| TransactionDependencyError::NotFound(format!("cell {out_point}")))
    }

    fn get_cell_data(
        &self,
        out_point: &OutPoint,
    ) -> Result<ckb_types::bytes::Bytes, TransactionDependencyError> {
        let lag = self.access.indexer_lag_blocks();
        let visible_tip = (lag > 0).then(|| self.clock.tip().number().saturating_sub(lag));
        let state = self.state.read().unwrap();
        let hash: Hash256 = out_point.tx_hash().into();
        let idx: u32 = out_point.index().unpack();
        state
            .txs
            .get(&hash)
            .filter(|resp| {
                !matches!(
                    resp.tx_status,
                    TxStatus::Committed(block, _, _) if visible_tip.is_some_and(|vtip| block > vtip)
                )
            })
            .and_then(|resp| resp.transaction.as_ref())
            .and_then(|tx| tx.outputs_data().get(idx as usize))
            .map(|d| d.raw_data())
            .ok_or_else(|| TransactionDependencyError::NotFound(format!("cell data {out_point}")))
    }

    fn get_header(&self, block_hash: &Byte32) -> Result<ChainHeader, TransactionDependencyError> {
        let lag = self.access.indexer_lag_blocks();
        let visible_tip = (lag > 0).then(|| self.clock.tip().number().saturating_sub(lag));
        let state = self.state.read().unwrap();
        let target: H256 = block_hash.unpack();
        for record in state.txs.values() {
            if let TxStatus::Committed(number, ref hash, _) = record.tx_status {
                if hash == &target {
                    if visible_tip.is_some_and(|vtip| number > vtip) {
                        return Err(TransactionDependencyError::NotFound(format!(
                            "header {block_hash}"
                        )));
                    }
                    return Ok(self.clock.header(number));
                }
            }
        }
        let genesis = self.clock.header(0);
        if genesis.hash() == *block_hash {
            return Ok(genesis);
        }
        Err(TransactionDependencyError::NotFound(format!(
            "header {block_hash}"
        )))
    }

    fn get_block_extension(
        &self,
        _block_hash: &Byte32,
    ) -> Result<Option<ckb_types::packed::Bytes>, TransactionDependencyError> {
        Ok(None)
    }
}

/// Cell collector for real `CkbChainActor` funding that auto-tops-up CKB/SimpleUDT
/// wallet UTXOs deterministically when enabled (and allows disabling for UTXO exhaustion tests).
#[derive(Clone)]
pub(crate) struct SimulatedNodeCellCollector {
    state: Arc<RwLock<MockChainState>>,
    clock: Arc<SimulatedChainClock>,
    access: SimulatedChainAccess,
    auto_topup: Arc<std::sync::atomic::AtomicBool>,
    locked: BTreeSet<OutPoint>,
}

impl SimulatedNodeCellCollector {
    fn maybe_topup(&self, query: &CellQueryOptions) {
        if !self.auto_topup.load(Ordering::Relaxed) || self.access.indexer_lag_blocks() > 0 {
            return;
        }
        let (lock, udt_type) = match query.primary_type {
            ckb_sdk::traits::PrimaryScriptType::Lock => {
                (query.primary_script.clone(), query.secondary_script.clone())
            }
            ckb_sdk::traits::PrimaryScriptType::Type => match query.secondary_script.clone() {
                Some(lock) => (lock, Some(query.primary_script.clone())),
                None => return,
            },
        };
        let mut chain = self.state.write().unwrap();
        let matching: Vec<_> = live_cells(&chain)
            .into_iter()
            .filter(|cell| {
                !self.locked.contains(&cell.out_point) && query.match_cell(cell, u64::MAX)
            })
            .collect();
        let matching_capacity: u64 = matching.iter().fold(0u64, |sum, c| {
            sum.saturating_add(c.output.capacity().unpack())
        });
        let need_capacity = query.min_total_capacity.max(500_000 * 100_000_000);
        if matching.len() >= 2 && matching_capacity >= need_capacity {
            return;
        }
        self.clock.activate();
        let nonce = chain.txs.len() as u64;
        if let Some(udt_script) = udt_type {
            // Mint 4 deterministic SimpleUDT cells (1_000_000_000_000_000 UDT + 200 CKB each).
            let mut builder = TransactionBuilder::default();
            let udt_amount: u128 = 1_000_000_000_000_000;
            for _ in 0..4 {
                builder = builder
                    .output(
                        CellOutput::new_builder()
                            .capacity(Capacity::shannons(200 * 100_000_000).pack())
                            .lock(lock.clone())
                            .type_(Some(udt_script.clone()).pack())
                            .build(),
                    )
                    .output_data(udt_amount.to_le_bytes().pack());
            }
            let tx = builder
                .witness(ckb_types::bytes::Bytes::from(nonce.to_le_bytes().to_vec()).pack())
                .build();
            chain.mint_genesis_tx(tx);
        } else {
            // Mint 8 deterministic CKB cells (500_000 CKB each).
            let mut builder = TransactionBuilder::default();
            for _ in 0..8 {
                builder = builder
                    .output(
                        CellOutput::new_builder()
                            .capacity(Capacity::shannons(500_000 * 100_000_000).pack())
                            .lock(lock.clone())
                            .build(),
                    )
                    .output_data(ckb_types::packed::Bytes::default());
            }
            let tx = builder
                .witness(ckb_types::bytes::Bytes::from(nonce.to_le_bytes().to_vec()).pack())
                .build();
            chain.mint_genesis_tx(tx);
        }
    }
}

#[async_trait::async_trait]
impl CellCollector for SimulatedNodeCellCollector {
    async fn collect_live_cells_async(
        &mut self,
        query: &CellQueryOptions,
        apply: bool,
    ) -> Result<(Vec<LiveCell>, u64), CellCollectorError> {
        self.collect_live_cells(query, apply)
    }

    fn collect_live_cells(
        &mut self,
        query: &CellQueryOptions,
        apply: bool,
    ) -> Result<(Vec<LiveCell>, u64), CellCollectorError> {
        self.maybe_topup(query);
        let mut selected = Vec::new();
        let mut capacity = 0u64;
        let lag = self.access.indexer_lag_blocks();
        let state = self.state.read().unwrap();
        let candidates = if lag > 0 {
            let visible_tip = self.clock.tip().number().saturating_sub(lag);
            live_cells_as_of(&state, visible_tip)
        } else {
            live_cells(&state)
        };
        for cell in candidates {
            if self.locked.contains(&cell.out_point) || !query.match_cell(&cell, u64::MAX) {
                continue;
            }
            capacity = capacity.saturating_add(cell.output.capacity().unpack());
            selected.push(cell);
            if capacity >= query.min_total_capacity {
                break;
            }
        }
        if apply {
            self.locked
                .extend(selected.iter().map(|cell| cell.out_point.clone()));
        }
        Ok((selected, capacity))
    }

    fn lock_cell(&mut self, out_point: OutPoint, _: u64) -> Result<(), CellCollectorError> {
        self.locked.insert(out_point);
        Ok(())
    }

    fn apply_tx(&mut self, tx: Transaction, _: u64) -> Result<(), CellCollectorError> {
        self.locked.extend(tx.into_view().input_pts_iter());
        Ok(())
    }

    fn reset(&mut self) {
        self.locked.clear();
    }
}

/// Real `CkbChainActor` backend wired to the shared in-memory `SimulatedChain`.
#[derive(Clone)]
pub(crate) struct SimulatedNodeCkbBackend {
    state: Arc<RwLock<MockChainState>>,
    clock: Arc<SimulatedChainClock>,
    access: SimulatedChainAccess,
    tx_mutator: OnChainTxMutator,
    node_privkey: Privkey,
    auto_topup: Arc<std::sync::atomic::AtomicBool>,
}

impl std::fmt::Debug for SimulatedNodeCkbBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SimulatedNodeCkbBackend")
            .finish_non_exhaustive()
    }
}

impl SimulatedNodeCkbBackend {
    pub(crate) fn new(
        state: Arc<RwLock<MockChainState>>,
        clock: Arc<SimulatedChainClock>,
        access: SimulatedChainAccess,
        tx_mutator: OnChainTxMutator,
        node_privkey: Privkey,
        auto_topup: Arc<std::sync::atomic::AtomicBool>,
    ) -> Self {
        Self {
            state,
            clock,
            access,
            tx_mutator,
            node_privkey,
            auto_topup,
        }
    }
}

#[async_trait::async_trait]
impl SimulatedCkbActorBackend for SimulatedNodeCkbBackend {
    async fn before_actor_request(&self, request: &'static str) -> anyhow::Result<()> {
        self.access.before(ChainEndpoint::Actor, request).await
    }

    fn chain_client(&self) -> Arc<dyn CkbChainClient> {
        let mut client = MockCkbChainClient::new(self.state.clone());
        client.simulation_hook = Some(Arc::new(self.access.clone()));
        Arc::new(client)
    }

    fn cell_dep_resolver(&self) -> Box<dyn CellDepResolver + Send + Sync> {
        Box::new(SimulatedCellDepResolver)
    }

    fn header_dep_resolver(&self) -> Box<dyn HeaderDepResolver + Send + Sync> {
        Box::new(SimulatedHeaderDepResolver {
            state: self.state.clone(),
            clock: self.clock.clone(),
            access: self.access.clone(),
        })
    }

    fn cell_collector(&self) -> Box<dyn CellCollector + Send + Sync> {
        Box::new(SimulatedNodeCellCollector {
            state: self.state.clone(),
            clock: self.clock.clone(),
            access: self.access.clone(),
            auto_topup: self.auto_topup.clone(),
            locked: BTreeSet::new(),
        })
    }

    fn tx_dep_provider(&self) -> Box<dyn TransactionDependencyProvider + Send + Sync> {
        Box::new(SimulatedTxDepProvider {
            state: self.state.clone(),
            clock: self.clock.clone(),
            access: self.access.clone(),
        })
    }

    fn is_cell_spent_sync(&self, out_point: &OutPoint) -> bool {
        let state = self.state.read().unwrap();
        let lag = self.access.indexer_lag_blocks();
        if lag > 0 {
            let visible_tip = self.clock.tip().number().saturating_sub(lag);
            return cell_spent_by_block(&state, out_point, visible_tip)
                || confirmed_cell(&state, out_point).is_none_or(|c| c.block_number > visible_tip);
        }
        state.cell_status.get(out_point) == Some(&CellStatus::Consumed)
            || confirmed_cell(&state, out_point).is_none()
    }

    async fn send_transaction(&self, tx: TransactionView) -> Result<(), RpcError> {
        self.clock.activate();
        self.tx_mutator
            .submit_with_mutation(
                &mut self.state.write().unwrap(),
                tx,
                Some(&self.node_privkey),
            )
            .map(|_| ())
            .map_err(map_submit_error_301)
    }
}

#[cfg(test)]
mod consensus_validation_tests {
    use ckb_types::core::tx_pool::TxStatus;
    use ckb_types::core::TransactionBuilder;
    use ckb_types::packed::{Bytes, CellInput, CellOutput, OutPoint, Script};
    use ckb_types::prelude::*;
    use fnn::ckb::tests::test_utils::{MockChainState, SimulatedChainDriver};
    use fnn::fiber::Hash256;

    use super::SimulatedChainClock;

    fn seed_confirmed_cell(
        state: &mut MockChainState,
        capacity: u64,
        lock: Script,
        type_script: Option<Script>,
        data: Vec<u8>,
    ) -> OutPoint {
        let mut output_builder = CellOutput::new_builder().capacity(capacity).lock(lock);
        if let Some(ts) = type_script {
            output_builder = output_builder.type_(Some(ts).pack());
        }
        let tx = TransactionBuilder::default()
            .output(output_builder.build())
            .output_data(data.pack())
            .build();
        let hash: Hash256 = tx.hash().into();
        state.txs.insert(
            hash,
            fnn::ckb::client::GetTxResponse {
                transaction: Some(tx.clone()),
                tx_status: TxStatus::Committed(1, ckb_types::H256::from([0x11; 32]), 0),
            },
        );
        OutPoint::new(tx.hash(), 0)
    }

    #[test]
    fn sabotage_under_occupied_capacity_output_is_rejected() {
        let clock = SimulatedChainClock::default();
        clock.activate();
        let mut state = MockChainState::new();
        let lock_58 = Script::new_builder()
            .code_hash(ckb_types::packed::Byte32::new([0x22; 32]))
            .args([0xaau8; 58].pack())
            .build();
        let input_op = seed_confirmed_cell(
            &mut state,
            200_000_000_000,
            lock_58.clone(),
            None,
            vec![],
        );

        // 58-byte args lock cell has occupied_capacity = 99 CKB (9_900_000_000 shannons);
        // 50 CKB must be rejected by CKB consensus validation.
        let bad_tx = TransactionBuilder::default()
            .input(CellInput::new(input_op, 0))
            .output(
                CellOutput::new_builder()
                    .capacity(5_000_000_000u64)
                    .lock(lock_58)
                    .build(),
            )
            .output_data(Bytes::default())
            .build();
        let err = clock
            .validate_spend(&state, &bad_tx)
            .expect_err("under-occupied-capacity output must be rejected");
        assert!(
            err.to_string().contains("below occupied_capacity"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn sabotage_udt_inflation_without_owner_lock_is_rejected() {
        let clock = SimulatedChainClock::default();
        clock.activate();
        let mut state = MockChainState::new();
        let user_lock = Script::new_builder()
            .code_hash(ckb_types::packed::Byte32::new([0x33; 32]))
            .args([0x01u8; 20].pack())
            .build();
        let udt_type = Script::new_builder()
            .code_hash(ckb_types::packed::Byte32::new([0x44; 32]))
            .args([0x99u8; 32])
            .build();
        let input_op = seed_confirmed_cell(
            &mut state,
            200_000_000_000,
            user_lock.clone(),
            Some(udt_type.clone()),
            100u128.to_le_bytes().to_vec(),
        );

        let inflating_tx = TransactionBuilder::default()
            .input(CellInput::new(input_op, 0))
            .output(
                CellOutput::new_builder()
                    .capacity(200_000_000_000u64)
                    .lock(user_lock)
                    .type_(Some(udt_type).pack())
                    .build(),
            )
            .output_data(200u128.to_le_bytes().to_vec().pack())
            .build();
        let err = clock
            .validate_spend(&state, &inflating_tx)
            .expect_err("UDT inflation without owner lock must be rejected");
        assert!(
            err.to_string().contains("inflates UDT"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn sabotage_udt_output_overflow_and_truncated_data_are_rejected() {
        let clock = SimulatedChainClock::default();
        clock.activate();
        let mut state = MockChainState::new();
        let user_lock = Script::new_builder()
            .code_hash(ckb_types::packed::Byte32::new([0x33; 32]))
            .args([0x01u8; 20].pack())
            .build();
        let udt_type = Script::new_builder()
            .code_hash(ckb_types::packed::Byte32::new([0x44; 32]))
            .args([0x99u8; 32])
            .build();
        let input_op = seed_confirmed_cell(
            &mut state,
            400_000_000_000,
            user_lock.clone(),
            Some(udt_type.clone()),
            u128::MAX.to_le_bytes().to_vec(),
        );

        let overflow_tx = TransactionBuilder::default()
            .input(CellInput::new(input_op.clone(), 0))
            .output(
                CellOutput::new_builder()
                    .capacity(200_000_000_000u64)
                    .lock(user_lock.clone())
                    .type_(Some(udt_type.clone()).pack())
                    .build(),
            )
            .output(
                CellOutput::new_builder()
                    .capacity(200_000_000_000u64)
                    .lock(user_lock.clone())
                    .type_(Some(udt_type.clone()).pack())
                    .build(),
            )
            .output_data(u128::MAX.to_le_bytes().to_vec().pack())
            .output_data(1u128.to_le_bytes().to_vec().pack())
            .build();
        let err = clock
            .validate_spend(&state, &overflow_tx)
            .expect_err("UDT output sum overflow must be rejected");
        assert!(
            err.to_string().contains("amount overflow"),
            "unexpected error: {err}"
        );

        let truncated_tx = TransactionBuilder::default()
            .input(CellInput::new(input_op, 0))
            .output(
                CellOutput::new_builder()
                    .capacity(200_000_000_000u64)
                    .lock(user_lock)
                    .type_(Some(udt_type).pack())
                    .build(),
            )
            .output_data([0u8; 8].pack())
            .build();
        let err = clock
            .validate_spend(&state, &truncated_tx)
            .expect_err("truncated < 16 byte UDT output data must be rejected");
        assert!(
            err.to_string().contains("truncated UDT data"),
            "unexpected error: {err}"
        );
    }
}
