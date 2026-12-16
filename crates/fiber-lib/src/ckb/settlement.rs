//! On-chain `commitment-lock` witness codec, transition classifier, and linear
//! forward-walk settlement liveness checker.
//!
//! This module is WASM-compatible and serves as the single source of truth for
//! `commitment-lock` settlement rules shared by the watchtower, network actor,
//! and on-chain TLC reconciliation.

use std::collections::HashSet;

use ckb_jsonrpc_types::JsonBytes;
use ckb_sdk::rpc::ckb_indexer::{CellType, Order, ScriptType, SearchKey, SearchMode, Tx};
use ckb_sdk::util::blake160;
#[cfg(any(feature = "watchtower", test))]
use ckb_sdk::{Since, SinceType};
use ckb_types::{
    core::TransactionView,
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
const MAX_SPENDING_TX_PAGES: usize = 1000;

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
    /// `two_parties_all_settled || new_amount == 0`: unconditionally terminal regardless of
    /// `output[0]` (the contract skips all successor checks).
    Terminal { witness: SettlementWitness },
    /// `new_amount > 0 && !two_parties_all_settled` and `output[0]` satisfies every
    /// `commitment-lock` successor invariant.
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

    if two_parties_all_settled || new_amount == 0 {
        return SettlementTransition::Terminal {
            witness: settlement_witness,
        };
    }

    let mut next_sw = settlement_witness.clone();
    if !next_sw.update() {
        return SettlementTransition::Invalid("failed to update settlement witness");
    }
    let next_hash = blake160(&next_sw.to_witness()).0;

    let Some(output0) = tx.raw().outputs().get(0) else {
        return SettlementTransition::Invalid("missing successor output[0]");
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
        return SettlementTransition::Invalid("successor output[0] lock mismatch");
    }

    if let Some(udt_type_script) = udt_type {
        if output0.type_().to_opt() != Some(udt_type_script) {
            return SettlementTransition::Invalid("successor output[0] UDT type mismatch");
        }
        let Some(output0_data) = tx.raw().outputs_data().get(0) else {
            return SettlementTransition::Invalid("missing successor output_data[0]");
        };
        let output0_data_raw = output0_data.raw_data();
        if output0_data_raw.len() < 16 {
            return SettlementTransition::Invalid("successor output_data[0] UDT data too short");
        }
        let output0_udt_amount =
            u128::from_le_bytes(output0_data_raw[0..16].try_into().expect("checked length"));
        if output0_udt_amount != new_amount {
            return SettlementTransition::Invalid("successor output[0] UDT amount mismatch");
        }
        if !is_party_settlement && output0.capacity() != input_output.capacity() {
            return SettlementTransition::Invalid("successor output[0] UDT capacity mismatch");
        }
    } else {
        // Deployed commitment-lock binaries prior to the CKB successor type-script check
        // only enforce `output_capacity == new_amount` when the input has no type script;
        // newer binaries enforce `output[0].type_.is_none()` on-chain already.
        if u64::from(output0.capacity()) as u128 != new_amount {
            return SettlementTransition::Invalid("successor output[0] CKB capacity mismatch");
        }
    }

    SettlementTransition::Successor {
        witness: settlement_witness,
    }
}

/// Paginate the CKB indexer for `lock_script` (`SearchMode::Exact`) to locate the unique
/// committed transaction that spends `outpoint`, returning `(tx, input_index)`.
async fn find_spending_tx<C: CkbChainClient>(
    chain_client: &C,
    outpoint: &OutPoint,
    lock_script: &Script,
) -> Result<Option<(TransactionView, usize)>, anyhow::Error> {
    let search_key = SearchKey {
        script: lock_script.clone().into(),
        script_type: ScriptType::Lock,
        script_search_mode: Some(SearchMode::Exact),
        with_data: None,
        filter: None,
        group_by_transaction: Some(false),
    };
    let mut after: Option<JsonBytes> = None;
    let mut seen_tx_hashes: HashSet<H256> = HashSet::new();

    for _ in 0..MAX_SPENDING_TX_PAGES {
        let page = chain_client
            .get_transactions(
                search_key.clone(),
                Order::Asc,
                SPENDING_TX_PAGE_LIMIT,
                after.clone(),
            )
            .await?;

        for tx_item in &page.objects {
            let tx_hash = match tx_item {
                Tx::Ungrouped(tx) if matches!(tx.io_type, CellType::Input) => tx.tx_hash.clone(),
                Tx::Ungrouped(_) => continue,
                Tx::Grouped(tx) => {
                    if !tx
                        .cells
                        .iter()
                        .any(|(io_type, _)| matches!(io_type, CellType::Input))
                    {
                        continue;
                    }
                    tx.tx_hash.clone()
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
                return Ok(Some((tx, input_idx)));
            }
        }

        if page.objects.len() < SPENDING_TX_PAGE_LIMIT as usize
            || page.last_cursor.is_empty()
            || after.as_ref() == Some(&page.last_cursor)
        {
            return Ok(None);
        }
        after = Some(page.last_cursor);
    }

    Err(anyhow::anyhow!(
        "spending tx search for {:?} exceeded {} pages",
        outpoint,
        MAX_SPENDING_TX_PAGES
    ))
}

/// Walk forward along the linear `commitment-lock` UTXO chain starting from `first_outpoint`
/// and report whether a genuine commitment settlement cell is still live on-chain.
///
/// - `Ok(true)`: the current cell on the settlement chain is live (settlement in progress).
/// - `Ok(false)`: the chain reached a committed `Terminal` settlement or `Revocation` spend.
/// - `Err(...)`: RPC failure, indexer lag/reorg (cell not live yet spending tx not indexed),
///   invalid transition, or hop limit exceeded (fail-closed so callers retry on the next tick).
pub(crate) async fn has_live_settlement_cell<C: CkbChainClient>(
    chain_client: &C,
    first_outpoint: &OutPoint,
    first_output: &CellOutput,
    first_output_data: &[u8],
) -> Result<bool, anyhow::Error> {
    if !valid_v2_commitment_args(&first_output.lock().args().raw_data()) {
        return Err(anyhow::anyhow!(
            "invalid initial commitment lock args for {:?}",
            first_outpoint
        ));
    }

    let mut cur_outpoint = first_outpoint.clone();
    let mut cur_output = first_output.clone();
    let mut cur_data = first_output_data.to_vec();

    for _ in 0..MAX_SETTLEMENT_HOPS {
        let cell_status = chain_client
            .get_live_cell(cur_outpoint.clone(), false)
            .await?;
        if cell_status.status == "live" {
            return Ok(true);
        }

        let Some((spend_tx, input_idx)) =
            find_spending_tx(chain_client, &cur_outpoint, &cur_output.lock()).await?
        else {
            return Err(anyhow::anyhow!(
                "commitment cell {:?} is not live but no committed spending tx was found",
                cur_outpoint
            ));
        };

        match classify_settlement_transition(&cur_output, &cur_data, &spend_tx.data(), input_idx) {
            SettlementTransition::Successor { .. } => {
                let Some(next_output) = spend_tx.outputs().get(0) else {
                    return Err(anyhow::anyhow!(
                        "successor tx {:?} missing output[0]",
                        spend_tx.hash()
                    ));
                };
                let next_data = spend_tx
                    .outputs_data()
                    .get(0)
                    .map(|b| b.raw_data().to_vec())
                    .unwrap_or_default();
                cur_outpoint = OutPoint::new(spend_tx.hash(), 0);
                cur_output = next_output;
                cur_data = next_data;
            }
            SettlementTransition::Terminal { .. } | SettlementTransition::Revocation => {
                return Ok(false);
            }
            SettlementTransition::Invalid(reason) => {
                return Err(anyhow::anyhow!(
                    "invalid settlement transition spending {:?} in tx {:?}: {}",
                    cur_outpoint,
                    spend_tx.hash(),
                    reason
                ));
            }
        }
    }

    Err(anyhow::anyhow!(
        "settlement chain from {:?} exceeded {} hops",
        first_outpoint,
        MAX_SETTLEMENT_HOPS
    ))
}

#[cfg(test)]
pub(crate) mod tests;
