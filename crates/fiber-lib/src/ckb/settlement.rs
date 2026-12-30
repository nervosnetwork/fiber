//! On-chain `commitment-lock` witness codec, transition classifier, and linear
//! forward-walk settlement liveness checker.
//!
//! This module is WASM-compatible and serves as the single source of truth for
//! `commitment-lock` settlement rules shared by the watchtower, network actor,
//! and on-chain TLC reconciliation.

use std::collections::HashSet;

use ckb_jsonrpc_types::JsonBytes;
use ckb_sdk::rpc::ckb_indexer::{
    CellType, Order, ScriptType, SearchKey, SearchKeyFilter, SearchMode, Tx,
};
use ckb_sdk::util::blake160;
#[cfg(any(feature = "watchtower", test))]
use ckb_sdk::{Since, SinceType};
use ckb_types::{
    bytes::Bytes,
    core::{tx_pool::TxStatus, TransactionView},
    packed::{CellOutput, OutPoint, Script, Transaction},
    H256,
};
use fiber_types::{channel_v2_validation::XUDT_COMPATIBLE_WITNESS, ChannelFeatures, Hash256};

use crate::ckb::client::CkbChainClient;

/// Minimum length of a valid `commitment-lock` revocation witness:
/// `XUDT_COMPATIBLE_WITNESS (16) || 0x00 (1) || commitment_number (8) || pubkey (32) || signature (64)`.
pub(crate) const REVOCATION_WITNESS_LEN: usize = XUDT_COMPATIBLE_WITNESS.len() + 1 + 8 + 32 + 64;

/// Maximum number of settlement hops walked forward before failing closed.
/// A commitment cell has at most 255 HTLCs + 2 party settlements = 257 transitions.
pub(crate) const MAX_SETTLEMENT_HOPS: usize = 258;

const SPENDING_TX_PAGE_LIMIT: u32 = 100;
/// Default maximum number of indexer pages fetched per settlement check tick.
pub(crate) const MAX_PAGES_PER_TICK: usize = 10;

/// Resumable state for walking a channel's `commitment-lock` settlement UTXO chain
/// across periodic ticks without restarting from page 0.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SettlementWalkCursor {
    /// Initial commitment outpoint this walk started from; used to detect reorgs
    /// that replace the commitment transaction itself.
    pub initial_outpoint: OutPoint,
    pub outpoint: OutPoint,
    pub output: CellOutput,
    pub output_data: Bytes,
    pub created_block: Option<u64>,
    pub after_cursor: Option<JsonBytes>,
    pub hops_walked: usize,
}

/// Result of a bounded-budget forward walk along a channel's `commitment-lock` chain.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SettlementCheckOutcome {
    /// Current commitment cell on the chain is still live on-chain.
    Live(SettlementWalkCursor),
    /// Per-tick indexer page budget was exhausted before locating the spending tx;
    /// callers should persist the cursor and resume on the next tick.
    InProgress(SettlementWalkCursor),
    /// The chain reached a committed `Terminal` settlement or `Revocation` spend.
    Completed,
}

pub(crate) fn valid_v2_commitment_args(args: &[u8]) -> bool {
    args.len() == ChannelFeatures::LOCK_ARGS_LEN && ChannelFeatures::from_bits(args[57]).is_ok()
}

struct WitnessReader<'a> {
    remaining: &'a [u8],
}

impl<'a> WitnessReader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { remaining: bytes }
    }

    fn is_empty(&self) -> bool {
        self.remaining.is_empty()
    }

    fn remaining(&self) -> &'a [u8] {
        self.remaining
    }

    fn take(&mut self, len: usize) -> Option<&'a [u8]> {
        if self.remaining.len() < len {
            return None;
        }
        let (value, remaining) = self.remaining.split_at(len);
        self.remaining = remaining;
        Some(value)
    }

    fn take_u8(&mut self) -> Option<u8> {
        self.take(1).map(|bytes| bytes[0])
    }

    fn take_array<const N: usize>(&mut self) -> Option<[u8; N]> {
        self.take(N)?.try_into().ok()
    }

    fn take_u128_le(&mut self) -> Option<u128> {
        Some(u128::from_le_bytes(self.take_array()?))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Htlc {
    pub(crate) htlc_type: u8,
    pub(crate) payment_amount: u128,
    pub(crate) payment_hash: Vec<u8>,
    pub(crate) remote_htlc_pubkey_hash: [u8; 20],
    pub(crate) local_htlc_pubkey_hash: [u8; 20],
    pub(crate) htlc_expiry: u64,
}

impl Htlc {
    pub(crate) fn build_from_witness(witness: &[u8]) -> Self {
        let payment_hash_len = ChannelFeatures::PAYMENT_HASH_LEN;
        let htlc_type = witness[0];
        let payment_amount = u128::from_le_bytes(witness[1..17].try_into().unwrap());
        let payment_hash = witness[17..17 + payment_hash_len].to_vec();
        let remote_start = 17 + payment_hash_len;
        let remote_htlc_pubkey_hash = witness[remote_start..remote_start + 20].try_into().unwrap();
        let local_start = remote_start + 20;
        let local_htlc_pubkey_hash = witness[local_start..local_start + 20].try_into().unwrap();
        let expiry_start = local_start + 20;
        let htlc_expiry = u64::from_le_bytes(witness[expiry_start..].try_into().unwrap());
        Self {
            htlc_type,
            payment_amount,
            payment_hash,
            remote_htlc_pubkey_hash,
            local_htlc_pubkey_hash,
            htlc_expiry,
        }
    }

    pub(crate) fn to_witness(&self) -> Vec<u8> {
        let mut vec = Vec::new();
        vec.push(self.htlc_type);
        vec.extend_from_slice(&self.payment_amount.to_le_bytes());
        vec.extend_from_slice(&self.payment_hash);
        vec.extend_from_slice(&self.remote_htlc_pubkey_hash);
        vec.extend_from_slice(&self.local_htlc_pubkey_hash);
        vec.extend_from_slice(&self.htlc_expiry.to_le_bytes());
        vec
    }

    #[cfg(any(feature = "watchtower", test))]
    pub(crate) fn is_offered(&self) -> bool {
        self.htlc_type & 0b0000001 == 0
    }

    #[cfg(any(feature = "watchtower", test))]
    pub(crate) fn absolute_expiry(&self) -> Option<u64> {
        let since = Since::from_raw_value(self.htlc_expiry);
        if since.is_absolute() {
            match since.extract_metric() {
                Some((SinceType::Timestamp, expiry)) => expiry.checked_mul(1000),
                _ => None,
            }
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Unlock {
    pub(crate) unlock_type: u8,
    pub(crate) with_preimage: bool,
    pub(crate) signature: [u8; 65],
    pub(crate) preimage: Option<Hash256>,
}

impl Unlock {
    pub(crate) fn build_from_witness(witness: &[u8]) -> Option<Self> {
        if witness.len() < 67 {
            return None;
        }
        let unlock_type = witness[0];
        let with_preimage = match witness[1] {
            0 => false,
            1 => true,
            _ => return None,
        };
        if with_preimage && witness.len() < 99 {
            return None;
        }
        let signature = witness[2..67].try_into().unwrap();
        let preimage = if with_preimage {
            let preimage: [u8; 32] = witness[67..99].try_into().unwrap();
            Some(preimage.into())
        } else {
            None
        };
        Some(Self {
            unlock_type,
            with_preimage,
            signature,
            preimage,
        })
    }

    #[cfg(any(feature = "watchtower", test))]
    pub(crate) fn to_witness(&self) -> Vec<u8> {
        let mut vec = Vec::new();
        vec.push(self.unlock_type);
        vec.push(if self.with_preimage { 1 } else { 0 });
        vec.extend_from_slice(&self.signature);
        if self.with_preimage {
            vec.extend_from_slice(self.preimage.unwrap().as_ref());
        }
        vec
    }

    pub(crate) fn witness_len(&self) -> usize {
        if self.with_preimage {
            99
        } else {
            67
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SettlementWitness {
    pub(crate) pending_htlc_count: usize,
    pub(crate) pending_htlcs: Vec<Htlc>,
    pub(crate) settlement_remote_pubkey_hash: [u8; 20],
    pub(crate) settlement_remote_amount: u128,
    pub(crate) settlement_local_pubkey_hash: [u8; 20],
    pub(crate) settlement_local_amount: u128,
    pub(crate) unlocks: Vec<Unlock>,
}

impl SettlementWitness {
    #[cfg(any(feature = "watchtower", test))]
    pub(crate) fn build_from_witness(witness: &[u8]) -> Option<Self> {
        Self::build_from_witness_with_body_end(witness).map(|(sw, _)| sw)
    }

    fn build_from_witness_with_body_end(witness: &[u8]) -> Option<(Self, usize)> {
        let payment_hash_len = ChannelFeatures::PAYMENT_HASH_LEN;
        let htlc_script_len = 65 + payment_hash_len;
        let mut reader = WitnessReader::new(witness);
        let _unlock_count = reader.take_u8()?;
        let pending_htlc_count = reader.take_u8()? as usize;

        let mut pending_htlcs = Vec::with_capacity(pending_htlc_count);
        for _ in 0..pending_htlc_count {
            pending_htlcs.push(Htlc::build_from_witness(reader.take(htlc_script_len)?));
        }

        let settlement_remote_pubkey_hash = reader.take_array::<20>()?;
        let settlement_remote_amount = reader.take_u128_le()?;
        let settlement_local_pubkey_hash = reader.take_array::<20>()?;
        let settlement_local_amount = reader.take_u128_le()?;
        let body_end = witness.len() - reader.remaining().len();

        let mut unlocks = Vec::new();
        while !reader.is_empty() {
            let unlock = Unlock::build_from_witness(reader.remaining())?;
            reader.take(unlock.witness_len())?;
            unlocks.push(unlock);
        }

        Some((
            Self {
                pending_htlc_count,
                pending_htlcs,
                settlement_remote_pubkey_hash,
                settlement_remote_amount,
                settlement_local_pubkey_hash,
                settlement_local_amount,
                unlocks,
            },
            body_end,
        ))
    }

    /// Update for next settlement; return false if the unlocks are invalid or duplicate.
    pub(crate) fn update(&mut self) -> bool {
        let mut settled_htlcs = HashSet::new();
        for unlock in self.unlocks.drain(0..) {
            match unlock.unlock_type {
                0xFF => {
                    self.settlement_local_amount = 0;
                    self.settlement_local_pubkey_hash = [0; 20];
                }
                0xFE => {
                    self.settlement_remote_amount = 0;
                    self.settlement_remote_pubkey_hash = [0; 20];
                }
                i if (i as usize) < self.pending_htlc_count => {
                    if !settled_htlcs.insert(i as usize) {
                        return false;
                    }
                }
                _ => return false,
            }
        }
        if !settled_htlcs.is_empty() {
            let mut current_index = 0usize;
            self.pending_htlcs.retain(|_| {
                let is_settled = settled_htlcs.contains(&current_index);
                current_index += 1;
                !is_settled
            });
            self.pending_htlc_count = self.pending_htlcs.len();
        }
        true
    }

    pub(crate) fn to_witness(&self) -> Vec<u8> {
        let mut vec = Vec::new();
        vec.push(self.pending_htlc_count as u8);
        for htlc in &self.pending_htlcs {
            vec.extend_from_slice(&htlc.to_witness());
        }
        vec.extend_from_slice(&self.settlement_remote_pubkey_hash);
        vec.extend_from_slice(&self.settlement_remote_amount.to_le_bytes());
        vec.extend_from_slice(&self.settlement_local_pubkey_hash);
        vec.extend_from_slice(&self.settlement_local_amount.to_le_bytes());
        vec
    }
}

/// Classification of a commitment-lock settlement transaction transition, mirroring
/// `commitment-lock/src/main.rs` on-chain rules.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SettlementTransition {
    /// Terminal settlement consuming the last commitment cell: either `two_parties_all_settled`,
    /// a CKB cell reaching `new_amount == 0`, or a UDT cell reaching `new_amount == 0` without a
    /// valid successor `output[0]`.
    Terminal { witness: SettlementWitness },
    /// `!two_parties_all_settled` and `output[0]` satisfies every `commitment-lock` successor
    /// invariant (including a UDT successor carrying `0` UDT and the unsettled party's reserved CKB).
    Successor { witness: SettlementWitness },
    /// Revocation spend (`witness[0..16] == XUDT_COMPATIBLE_WITNESS && witness[16] == 0x00`
    /// with at least `REVOCATION_WITNESS_LEN` bytes): ends the commitment chain.
    Revocation,
    /// Witness or successor output violates `commitment-lock` rules.
    Invalid(&'static str),
}

/// Classify whether `tx` spending `(input_output, input_output_data)` via `witness_index`
/// is a terminal settlement, a valid successor transition, a revocation, or invalid.
pub(crate) fn classify_settlement_transition(
    input_output: &CellOutput,
    input_output_data: &[u8],
    tx: &Transaction,
    witness_index: usize,
) -> SettlementTransition {
    let input_lock_args = input_output.lock().args().raw_data();
    if !valid_v2_commitment_args(&input_lock_args) {
        return SettlementTransition::Invalid("invalid input commitment lock args");
    }

    let Some(witness) = tx.witnesses().get(witness_index) else {
        return SettlementTransition::Invalid("missing settlement witness");
    };
    let witness = witness.raw_data();
    if witness.len() < 17 || witness[0..16] != XUDT_COMPATIBLE_WITNESS {
        return SettlementTransition::Invalid("invalid settlement witness header");
    }
    let unlock_count = witness[16];
    if unlock_count == 0 {
        if witness.len() < REVOCATION_WITNESS_LEN {
            return SettlementTransition::Invalid("revocation witness too short");
        }
        return SettlementTransition::Revocation;
    }
    if witness.len() <= 18 {
        return SettlementTransition::Invalid("invalid settlement witness header");
    }

    let witness_body = &witness[16..];
    let Some((settlement_witness, body_end)) =
        SettlementWitness::build_from_witness_with_body_end(witness_body)
    else {
        return SettlementTransition::Invalid("malformed settlement witness");
    };
    if settlement_witness.unlocks.is_empty() {
        return SettlementTransition::Invalid("empty unlocks");
    }
    if blake160(&witness_body[1..body_end]).0 != input_lock_args[36..56] {
        return SettlementTransition::Invalid("input settlement witness hash mismatch");
    }

    let udt_type = input_output.type_().to_opt();
    let input_amount: u128 = if udt_type.is_some() {
        if input_output_data.len() < 16 {
            return SettlementTransition::Invalid("input UDT data too short");
        }
        u128::from_le_bytes(input_output_data[0..16].try_into().expect("checked length"))
    } else {
        u64::from(input_output.capacity()) as u128
    };

    let mut new_amount = input_amount;
    let mut is_party_settlement = false;
    let mut two_parties_all_settled = false;
    let mut last_htlc_index: Option<u8> = None;

    for unlock in &settlement_witness.unlocks {
        if is_party_settlement {
            return SettlementTransition::Invalid("unlock after party settlement");
        }
        match unlock.unlock_type {
            0xFE => {
                is_party_settlement = true;
                new_amount = new_amount.saturating_sub(settlement_witness.settlement_remote_amount);
                if settlement_witness.settlement_local_pubkey_hash == [0u8; 20]
                    && settlement_witness.settlement_local_amount == 0
                {
                    two_parties_all_settled = true;
                }
            }
            0xFF => {
                is_party_settlement = true;
                new_amount = new_amount.saturating_sub(settlement_witness.settlement_local_amount);
                if settlement_witness.settlement_remote_pubkey_hash == [0u8; 20]
                    && settlement_witness.settlement_remote_amount == 0
                {
                    two_parties_all_settled = true;
                }
            }
            index => {
                if (index as usize) >= settlement_witness.pending_htlc_count {
                    return SettlementTransition::Invalid("htlc unlock index out of bounds");
                }
                if let Some(prev) = last_htlc_index {
                    if index <= prev {
                        return SettlementTransition::Invalid(
                            "htlc unlocks not strictly ascending",
                        );
                    }
                }
                last_htlc_index = Some(index);
                new_amount = new_amount.saturating_sub(
                    settlement_witness.pending_htlcs[index as usize].payment_amount,
                );
            }
        }
    }

    if two_parties_all_settled || (new_amount == 0 && udt_type.is_none()) {
        return SettlementTransition::Terminal {
            witness: settlement_witness,
        };
    }

    let mut next_sw = settlement_witness.clone();
    if !next_sw.update() {
        return SettlementTransition::Invalid("failed to update settlement witness");
    }
    let next_hash = blake160(&next_sw.to_witness()).0;

    let validate_successor = || -> Result<(), &'static str> {
        let Some(output0) = tx.raw().outputs().get(0) else {
            return Err("missing successor output[0]");
        };
        let input_lock = input_output.lock();
        let output0_lock = output0.lock();
        let output0_lock_args = output0_lock.args().raw_data();
        if output0_lock_args.len() != ChannelFeatures::LOCK_ARGS_LEN
            || output0_lock.code_hash() != input_lock.code_hash()
            || output0_lock.hash_type() != input_lock.hash_type()
            || output0_lock_args[0..36] != input_lock_args[0..36]
            || output0_lock_args[36..56] != next_hash
            || output0_lock_args[56] != 0x01
            || output0_lock_args[57] != input_lock_args[57]
        {
            return Err("successor output[0] lock mismatch");
        }

        if let Some(udt_type_script) = udt_type.as_ref() {
            if output0.type_().to_opt().as_ref() != Some(udt_type_script) {
                return Err("successor output[0] UDT type mismatch");
            }
            let Some(output0_data) = tx.raw().outputs_data().get(0) else {
                return Err("missing successor output_data[0]");
            };
            let output0_data_raw = output0_data.raw_data();
            if output0_data_raw.len() < 16 {
                return Err("successor output_data[0] UDT data too short");
            }
            let output0_udt_amount =
                u128::from_le_bytes(output0_data_raw[0..16].try_into().expect("checked length"));
            if output0_udt_amount != new_amount {
                return Err("successor output[0] UDT amount mismatch");
            }
            // Deployed commitment-lock only enforces exact capacity preservation on HTLC
            // unlocks while `new_amount > 0`; at `new_amount == 0` an on-chain tx may pay
            // miner fees from the commitment cell's excess CKB while still emitting a valid
            // 0-UDT successor cell holding the unsettled party's reserved CKB.
            if !is_party_settlement
                && new_amount > 0
                && output0.capacity() != input_output.capacity()
            {
                return Err("successor output[0] UDT capacity mismatch");
            }
        } else {
            // Deployed commitment-lock binaries prior to the CKB successor type-script check
            // only enforce `output_capacity == new_amount` when the input has no type script;
            // newer binaries enforce `output[0].type_.is_none()` on-chain already.
            if u64::from(output0.capacity()) as u128 != new_amount {
                return Err("successor output[0] CKB capacity mismatch");
            }
        }

        Ok(())
    };

    match validate_successor() {
        Ok(()) => SettlementTransition::Successor {
            witness: settlement_witness,
        },
        // In a UDT channel with `!two_parties_all_settled`, `new_amount == 0` means zero UDT
        // remains, but an honest settlement still emits a valid `output[0]` carrying the
        // unsettled party's reserved CKB (handled by `Ok(())` above). When no valid successor
        // `output[0]` is emitted, the contract skips `output[0]` checks at `new_amount == 0`,
        // so the commitment cell is terminally consumed.
        Err(_) if new_amount == 0 => SettlementTransition::Terminal {
            witness: settlement_witness,
        },
        Err(reason) => SettlementTransition::Invalid(reason),
    }
}

enum SpendSearchOutcome {
    Found {
        tx: TransactionView,
        input_idx: usize,
        block_number: Option<u64>,
        pages_used: usize,
    },
    ExhaustedBudget {
        next_cursor: JsonBytes,
    },
    NotFound,
}

/// Paginate the CKB indexer for `lock_script` (`SearchMode::Exact`, `group_by_transaction: true`)
/// within `max_pages` to locate the unique committed transaction that spends `outpoint`.
async fn find_spending_tx<C: CkbChainClient>(
    chain_client: &C,
    outpoint: &OutPoint,
    lock_script: &Script,
    created_block: Option<u64>,
    mut after: Option<JsonBytes>,
    max_pages: usize,
) -> Result<SpendSearchOutcome, anyhow::Error> {
    let filter = created_block.map(|block_number| SearchKeyFilter {
        block_range: Some([block_number.into(), (i64::MAX as u64).into()]),
        ..Default::default()
    });
    let search_key = SearchKey {
        script: lock_script.clone().into(),
        script_type: ScriptType::Lock,
        script_search_mode: Some(SearchMode::Exact),
        with_data: None,
        filter,
        group_by_transaction: Some(true),
    };
    let mut seen_tx_hashes: HashSet<H256> = HashSet::new();

    for page_idx in 0..max_pages {
        let page = chain_client
            .get_transactions(
                search_key.clone(),
                Order::Asc,
                SPENDING_TX_PAGE_LIMIT,
                after.clone(),
            )
            .await?;

        for tx_item in &page.objects {
            let (tx_hash, indexer_block_number) = match tx_item {
                Tx::Ungrouped(tx) if matches!(tx.io_type, CellType::Input) => {
                    (tx.tx_hash.clone(), u64::from(tx.block_number))
                }
                Tx::Ungrouped(_) => continue,
                Tx::Grouped(tx) => {
                    if !tx
                        .cells
                        .iter()
                        .any(|(io_type, _)| matches!(io_type, CellType::Input))
                    {
                        continue;
                    }
                    (tx.tx_hash.clone(), u64::from(tx.block_number))
                }
            };
            if !seen_tx_hashes.insert(tx_hash.clone()) {
                continue;
            }
            let resp = chain_client.get_transaction(tx_hash).await?;
            let Some(tx) = resp.transaction else {
                continue;
            };
            if let Some(input_idx) = tx
                .inputs()
                .into_iter()
                .position(|inp| inp.previous_output() == *outpoint)
            {
                let block_number = match resp.tx_status {
                    TxStatus::Committed(bn, _, _) if bn > 0 => Some(bn),
                    _ => Some(indexer_block_number),
                };
                return Ok(SpendSearchOutcome::Found {
                    tx,
                    input_idx,
                    block_number,
                    pages_used: page_idx + 1,
                });
            }
        }

        if page.objects.is_empty()
            || page.last_cursor.is_empty()
            || after.as_ref() == Some(&page.last_cursor)
        {
            return Ok(SpendSearchOutcome::NotFound);
        }
        after = Some(page.last_cursor);
    }

    match after {
        Some(next_cursor) => Ok(SpendSearchOutcome::ExhaustedBudget { next_cursor }),
        None => Ok(SpendSearchOutcome::NotFound),
    }
}

/// Walk forward along the linear `commitment-lock` UTXO chain starting from `first_outpoint`
/// (or resuming from `cursor`), bounded by `MAX_PAGES_PER_TICK` indexer pages per call.
///
/// Updates `cursor` in place:
/// - `Ok(Live(c))` / `Ok(InProgress(c))`: `cursor` is updated to `Some(c)` for the next tick.
/// - `Ok(Completed)`: `cursor` is cleared to `None`.
/// - `Err(...)` caused by reaching end-of-pagination (`NotFound`, e.g. indexer lag or reorg),
///   an invalid transition, or exceeding `MAX_SETTLEMENT_HOPS`: `cursor` is cleared to `None`
///   so the next tick restarts cleanly from `first_outpoint` (fail-closed).
/// - `Err(...)` caused by a transient RPC failure: `cursor` preserves the latest valid position.
pub(crate) async fn check_settlement_liveness<C: CkbChainClient>(
    chain_client: &C,
    first_outpoint: &OutPoint,
    first_output: &CellOutput,
    first_output_data: Bytes,
    first_created_block: Option<u64>,
    cursor: &mut Option<SettlementWalkCursor>,
) -> Result<SettlementCheckOutcome, anyhow::Error> {
    check_settlement_liveness_with_budget(
        chain_client,
        first_outpoint,
        first_output,
        first_output_data,
        first_created_block,
        cursor,
        MAX_PAGES_PER_TICK,
    )
    .await
}

pub(crate) async fn check_settlement_liveness_with_budget<C: CkbChainClient>(
    chain_client: &C,
    first_outpoint: &OutPoint,
    first_output: &CellOutput,
    first_output_data: Bytes,
    first_created_block: Option<u64>,
    cursor: &mut Option<SettlementWalkCursor>,
    max_pages: usize,
) -> Result<SettlementCheckOutcome, anyhow::Error> {
    if !valid_v2_commitment_args(&first_output.lock().args().raw_data()) {
        *cursor = None;
        return Err(anyhow::anyhow!(
            "invalid initial commitment lock args for {:?}",
            first_outpoint
        ));
    }

    let mut cur = match cursor.take() {
        Some(mut cached)
            if cached.initial_outpoint == *first_outpoint
                && valid_v2_commitment_args(&cached.output.lock().args().raw_data()) =>
        {
            if cached.outpoint == *first_outpoint
                && first_created_block.is_some()
                && cached.created_block != first_created_block
            {
                cached.created_block = first_created_block;
                cached.after_cursor = None;
            }
            cached
        }
        _ => SettlementWalkCursor {
            initial_outpoint: first_outpoint.clone(),
            outpoint: first_outpoint.clone(),
            output: first_output.clone(),
            output_data: first_output_data,
            created_block: first_created_block,
            after_cursor: None,
            hops_walked: 0,
        },
    };

    let mut remaining_pages = max_pages.max(1);

    while cur.hops_walked < MAX_SETTLEMENT_HOPS {
        let cell_status = match chain_client
            .get_live_cell(cur.outpoint.clone(), false)
            .await
        {
            Ok(status) => status,
            Err(err) => {
                // Drop any cached pagination cursor on RPC error so a stale or
                // backend-incompatible cursor cannot wedge subsequent ticks indefinitely.
                cur.after_cursor = None;
                *cursor = Some(cur);
                return Err(err);
            }
        };
        if cell_status.status == "live" {
            cur.after_cursor = None;
            *cursor = Some(cur.clone());
            return Ok(SettlementCheckOutcome::Live(cur));
        }

        if remaining_pages == 0 {
            *cursor = Some(cur.clone());
            return Ok(SettlementCheckOutcome::InProgress(cur));
        }

        let search_outcome = match find_spending_tx(
            chain_client,
            &cur.outpoint,
            &cur.output.lock(),
            cur.created_block,
            cur.after_cursor.clone(),
            remaining_pages,
        )
        .await
        {
            Ok(outcome) => outcome,
            Err(err) => {
                // Drop any cached pagination cursor on RPC error so a stale or
                // backend-incompatible cursor cannot wedge subsequent ticks indefinitely.
                cur.after_cursor = None;
                *cursor = Some(cur);
                return Err(err);
            }
        };

        let (spend_tx, input_idx, spend_block) = match search_outcome {
            SpendSearchOutcome::Found {
                tx,
                input_idx,
                block_number,
                pages_used,
            } => {
                remaining_pages = remaining_pages.saturating_sub(pages_used);
                (tx, input_idx, block_number)
            }
            SpendSearchOutcome::ExhaustedBudget { next_cursor } => {
                cur.after_cursor = Some(next_cursor);
                *cursor = Some(cur.clone());
                return Ok(SettlementCheckOutcome::InProgress(cur));
            }
            SpendSearchOutcome::NotFound => {
                // Either indexer lag or a reorg invalidated the cached outpoint / cursor.
                // Clear cursor so the next tick starts fresh from `first_outpoint` (fail-closed).
                *cursor = None;
                return Err(anyhow::anyhow!(
                    "commitment cell {:?} is not live but no committed spending tx was found",
                    cur.outpoint
                ));
            }
        };

        match classify_settlement_transition(
            &cur.output,
            &cur.output_data,
            &spend_tx.data(),
            input_idx,
        ) {
            SettlementTransition::Successor { .. } => {
                let Some(next_output) = spend_tx.outputs().get(0) else {
                    *cursor = None;
                    return Err(anyhow::anyhow!(
                        "successor tx {:?} missing output[0]",
                        spend_tx.hash()
                    ));
                };
                let next_data = spend_tx
                    .outputs_data()
                    .get(0)
                    .map(|b| b.raw_data())
                    .unwrap_or_default();
                cur.outpoint = OutPoint::new(spend_tx.hash(), 0);
                cur.output = next_output;
                cur.output_data = next_data;
                cur.created_block = spend_block;
                cur.after_cursor = None;
                cur.hops_walked += 1;
            }
            SettlementTransition::Terminal { .. } | SettlementTransition::Revocation => {
                *cursor = None;
                return Ok(SettlementCheckOutcome::Completed);
            }
            SettlementTransition::Invalid(reason) => {
                *cursor = None;
                return Err(anyhow::anyhow!(
                    "invalid settlement transition spending {:?} in tx {:?}: {}",
                    cur.outpoint,
                    spend_tx.hash(),
                    reason
                ));
            }
        }
    }

    *cursor = None;
    Err(anyhow::anyhow!(
        "settlement chain from {:?} exceeded {} hops",
        first_outpoint,
        MAX_SETTLEMENT_HOPS
    ))
}

#[cfg(test)]
pub(crate) mod tests;
