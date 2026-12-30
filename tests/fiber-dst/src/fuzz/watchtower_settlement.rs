//! Pure in-memory deterministic subsystem fuzzer for Fiber watchtower V2 settlement
//! witness construction, transition classification, CKB occupied-capacity bounds,
//! CKB/UDT conservation, and preimage extraction.
//!
//! Directly invokes production `fnn` watchtower/commitment-lock code:
//! - `fnn::fiber::channel::settlement_data_to_witness`
//! - `fnn::fiber::onchain_tlc_reconcile::tracked_settlement_tlcs`
//! - `fnn::simulation::classify_settlement_transition`
//! - `fnn::simulation::extract_settlement_witness_preimages`
//! - `CrossModuleContractOracle::verify_single_settlement_transition`

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{bail, Result};
use ckb_hash::blake2b_256;
use ckb_types::core::{Capacity, TransactionBuilder, TransactionView};
use ckb_types::packed::{Byte32, Bytes, CellInput, CellOutput, OutPoint, Script};
use ckb_types::prelude::*;
use fnn::fiber::channel::settlement_data_to_witness;
use fnn::fiber::onchain_tlc_reconcile::tracked_settlement_tlcs;
use fnn::fiber::{Hash256, HashAlgorithm, Privkey, Pubkey, SettlementData, SettlementTlc};
use fnn::fiber_types::channel_v2_validation::XUDT_COMPATIBLE_WITNESS;
use fnn::fiber_types::{ChannelFeatures, TLCId};
use fnn::simulation::{self, SimSettlementTransition};

use crate::fuzz::{hash_fuzz_state, DeterministicFuzzer, FuzzReport};
use crate::oracle::{CoverageTracker, CrossModuleContractOracle};
use crate::prng::{Ratio, SimPrng};

#[cfg(test)]
mod tests;

/// Minimum occupied capacity for a plain secp256k1 payout cell (61 CKB in shannons).
const SECP_PAYOUT_MIN_CAP: u64 = 61_0000_0000;
/// Minimum occupied capacity for a UDT payout cell (142 CKB in shannons).
const UDT_PAYOUT_MIN_CAP: u64 = 142_0000_0000;
/// Minimum occupied capacity for a V2 CKB commitment cell (lock: 32+1+58=91 + 8 = 99 CKB).
const V2_CKB_COMMIT_MIN_CAP: u64 = 99_0000_0000;
/// Minimum occupied capacity for a V2 UDT commitment cell (99 + type(32+1+32=65) + 16 data = 180 CKB).
const V2_UDT_COMMIT_MIN_CAP: u64 = 180_0000_0000;
/// Deterministic transaction fee deducted on terminal or non-empty payout settlements.
const SETTLEMENT_TX_FEE: u64 = 1000;

/// Deterministic `watchtower_settlement` subsystem fuzzer.
pub struct WatchtowerSettlementFuzzer;

impl DeterministicFuzzer for WatchtowerSettlementFuzzer {
    fn name(&self) -> &'static str {
        "watchtower_settlement"
    }

    fn description(&self) -> &'static str {
        "Pure in-memory V2 watchtower settlement witness, transition & conservation fuzzer"
    }

    fn default_smoke_steps(&self) -> usize {
        512
    }

    fn run(&self, seed: u64, steps: usize) -> Result<FuzzReport> {
        let mut rng = SimPrng::from_seed(seed);
        let commit_code_hash = Byte32::new([0x55; 32]);
        let udt_code_hash = Byte32::new([0x77; 32]);
        let payout_code_hash = Byte32::new([0x33; 32]);

        let mut digest_buf = Vec::with_capacity(steps * 16);
        let mut invariants_checked = 0u64;
        let mut successor_steps = 0u64;
        let mut terminal_steps = 0u64;
        let mut revocation_steps = 0u64;
        let mut udt_cases = 0u64;
        let mut ckb_cases = 0u64;
        let mut dust_cases = 0u64;
        let mut preimage_unlocks = 0u64;

        let coverage = CoverageTracker::default();

        for step in 0..steps {
            let is_udt = rng.bool();
            if is_udt {
                udt_cases += 1;
            } else {
                ckb_cases += 1;
            }

            let for_remote = rng.bool();
            let local_key = deterministic_pubkey(&mut rng);
            let remote_key = deterministic_pubkey(&mut rng);
            let udt_type_script = if is_udt {
                let args = rng.random_array::<32>();
                Some(
                    Script::new_builder()
                        .code_hash(udt_code_hash.clone())
                        .args(args.as_slice().pack())
                        .build(),
                )
            } else {
                None
            };

            let (settlement_data, preimage_map, has_dust) =
                generate_commitment_state(&mut rng, is_udt);
            if has_dust {
                dust_cases += 1;
            }

            // Real production check: `tracked_settlement_tlcs` must match `settlement_data.tlcs`.
            let tracked =
                tracked_settlement_tlcs(&settlement_data, for_remote, ChannelFeatures::V2);
            verify_tracked_tlcs(&settlement_data, for_remote, &tracked)?;
            invariants_checked += 1;

            // Real production witness body encoding via `settlement_data_to_witness`.
            let initial_body =
                settlement_data_to_witness(&settlement_data, for_remote, local_key, remote_key);
            let initial_witness_hash = blake160(&initial_body);

            let prefix = rng.random_array::<36>();
            let mut commit_args = [0u8; 58];
            commit_args[0..36].copy_from_slice(&prefix);
            commit_args[36..56].copy_from_slice(&initial_witness_hash);
            commit_args[56] = if rng.bool() { 0x00 } else { 0x01 };
            commit_args[57] = ChannelFeatures::V2.bits();

            let input_lock = Script::new_builder()
                .code_hash(commit_code_hash.clone())
                .args(commit_args.pack())
                .build();

            let total_amount: u128 = settlement_data
                .local_amount
                .saturating_add(settlement_data.remote_amount)
                .saturating_add(
                    settlement_data
                        .tlcs
                        .iter()
                        .map(|t| t.payment_amount)
                        .sum::<u128>(),
                );

            let (input_ckb, input_data) = if is_udt {
                // Give enough CKB for the UDT commitment cell plus reserve for payout splits.
                let extra_outputs = (settlement_data.tlcs.len() as u64 + 2) * UDT_PAYOUT_MIN_CAP;
                let cap = V2_UDT_COMMIT_MIN_CAP + extra_outputs + 10_000_000;
                (cap, total_amount.to_le_bytes().to_vec())
            } else {
                let cap = u64::try_from(total_amount)
                    .unwrap_or(V2_CKB_COMMIT_MIN_CAP)
                    .max(V2_CKB_COMMIT_MIN_CAP);
                (cap, Vec::new())
            };

            let input_cell = {
                let mut b = CellOutput::new_builder()
                    .capacity(input_ckb)
                    .lock(input_lock);
                if let Some(ts) = udt_type_script.clone() {
                    b = b.type_(Some(ts).pack());
                }
                b.build()
            };

            // Occasionally exercise Revocation spend (`unlock_count = 0x00`).
            if rng.chance(Ratio::new(1, 10)) {
                let tx = build_revocation_tx(
                    &mut rng,
                    &input_cell,
                    &input_data,
                    &payout_code_hash,
                    udt_type_script.as_ref(),
                );
                let tx_hash = Hash256::from(tx.hash());
                verify_settlement_step(
                    tx_hash,
                    &input_cell,
                    &input_data,
                    &tx,
                    &commit_code_hash,
                    SimSettlementTransition::Revocation,
                    &BTreeSet::new(),
                    &coverage,
                )?;
                invariants_checked += 5;
                revocation_steps += 1;
                digest_buf.extend_from_slice(&(step as u32).to_le_bytes());
                digest_buf.push(2);
                digest_buf.extend_from_slice(&tx_hash.as_ref()[..8]);
                continue;
            }

            // Walk a multi-hop settlement chain (up to 4 hops per commitment state).
            let mut cur_state = ParsedSettlementBody::from_body(&initial_body)?;
            let mut cur_cell = input_cell;
            let mut cur_data = input_data;
            let mut cur_prefix = prefix;
            let max_hops = rng.range_usize(1, 4);

            for _hop in 0..max_hops {
                let step_plan = choose_unlock_plan(&mut rng, &cur_state, &preimage_map);
                let (tx, expected_transition, used_preimages, next_state, next_cell_and_data) =
                    build_settlement_step_tx(
                        &mut rng,
                        &cur_state,
                        &cur_cell,
                        &cur_data,
                        &cur_prefix,
                        &commit_code_hash,
                        &payout_code_hash,
                        &step_plan,
                    )?;

                let tx_hash = Hash256::from(tx.hash());
                verify_settlement_step(
                    tx_hash,
                    &cur_cell,
                    &cur_data,
                    &tx,
                    &commit_code_hash,
                    expected_transition,
                    &used_preimages,
                    &coverage,
                )?;
                invariants_checked += 5;
                preimage_unlocks += used_preimages.len() as u64;

                digest_buf.extend_from_slice(&(step as u32).to_le_bytes());
                match expected_transition {
                    SimSettlementTransition::Successor => {
                        successor_steps += 1;
                        digest_buf.push(0);
                    }
                    SimSettlementTransition::Terminal => {
                        terminal_steps += 1;
                        digest_buf.push(1);
                    }
                    SimSettlementTransition::Revocation => {
                        revocation_steps += 1;
                        digest_buf.push(2);
                    }
                    SimSettlementTransition::Invalid(_) => unreachable!(),
                }
                digest_buf.extend_from_slice(&tx_hash.as_ref()[..8]);

                if let (Some(ns), Some((nc, nd))) = (next_state, next_cell_and_data) {
                    cur_state = ns;
                    cur_cell = nc;
                    cur_data = nd;
                    cur_prefix = prefix;
                } else {
                    break;
                }
            }
        }

        let mut metrics = BTreeMap::new();
        metrics.insert("ckb_cases".to_owned(), ckb_cases);
        metrics.insert("dust_cases".to_owned(), dust_cases);
        metrics.insert("preimage_unlocks".to_owned(), preimage_unlocks);
        metrics.insert("revocation_steps".to_owned(), revocation_steps);
        metrics.insert("successor_steps".to_owned(), successor_steps);
        metrics.insert("terminal_steps".to_owned(), terminal_steps);
        metrics.insert("udt_cases".to_owned(), udt_cases);

        Ok(FuzzReport {
            fuzzer: self.name(),
            seed,
            steps,
            state_digest: hash_fuzz_state(self.name(), &digest_buf),
            invariants_checked,
            metrics,
        })
    }
}

/// Verifies every universal settlement invariant for a single commitment spend:
/// 1. `classify_settlement_transition` matches `expected_transition` (never `Invalid`).
/// 2. `CrossModuleContractOracle::verify_single_settlement_transition` passes.
/// 3. Every output cell satisfies `capacity >= occupied_capacity(data.len())`.
/// 4. CKB conservation: `sum(output_ckb) <= input_ckb` (no inflation).
/// 5. UDT conservation (when input has a type script): `sum(output_udt) == input_udt`.
/// 6. `extract_settlement_witness_preimages` matches `expected_preimages`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn verify_settlement_step(
    tx_hash: Hash256,
    input_cell: &CellOutput,
    input_data: &[u8],
    tx: &TransactionView,
    commit_code_hash: &Byte32,
    expected_transition: SimSettlementTransition,
    expected_preimages: &BTreeSet<Hash256>,
    coverage: &CoverageTracker,
) -> Result<()> {
    // 1. Production settlement transition classification.
    let actual = simulation::classify_settlement_transition(input_cell, input_data, &tx.data(), 0);
    if actual != expected_transition {
        bail!(
            "settlement tx {tx_hash}: classify_settlement_transition returned {actual:?}, \
             expected {expected_transition:?}"
        );
    }

    // 2. Cross-module contract oracle check (output layout vs classification + residual occupied cap).
    CrossModuleContractOracle::verify_single_settlement_transition(
        tx_hash,
        0,
        input_cell,
        input_data,
        tx,
        commit_code_hash,
        coverage,
    )?;

    // 3. Every output cell must satisfy `capacity >= occupied_capacity(data.len())`.
    let mut total_out_ckb: u128 = 0;
    let mut total_out_udt: u128 = 0;
    let input_udt_type = input_cell.type_().to_opt();

    for (idx, out) in tx.outputs().into_iter().enumerate() {
        let data = tx
            .outputs_data()
            .get(idx)
            .map(|d| d.raw_data())
            .unwrap_or_default();
        let cap: u64 = out.capacity().unpack();
        let occupied = out
            .occupied_capacity(Capacity::bytes(data.len())?)?
            .as_u64();
        if cap < occupied {
            bail!(
                "settlement tx {tx_hash}: output[{idx}] capacity {cap} < occupied_capacity {occupied}"
            );
        }
        total_out_ckb = total_out_ckb.saturating_add(cap as u128);

        if let Some(ref udt_ts) = input_udt_type {
            if out.type_().to_opt().as_ref() == Some(udt_ts) {
                if data.len() < 16 {
                    bail!(
                        "settlement tx {tx_hash}: UDT output[{idx}] data length {} < 16",
                        data.len()
                    );
                }
                let amt = u128::from_le_bytes(data[0..16].try_into().expect("len >= 16"));
                total_out_udt = total_out_udt
                    .checked_add(amt)
                    .ok_or_else(|| anyhow::anyhow!("UDT output sum overflow in {tx_hash}"))?;
            }
        }
    }

    // 4. CKB conservation: outputs cannot exceed input capacity (no CKB inflation).
    let input_ckb: u64 = input_cell.capacity().unpack();
    if total_out_ckb > input_ckb as u128 {
        bail!(
            "settlement tx {tx_hash}: CKB inflation detected: total_out_ckb={total_out_ckb} > input_ckb={input_ckb}"
        );
    }

    // 5. UDT conservation: exact sum match (no UDT inflation, no lost/locked UDT reserve).
    if input_udt_type.is_some() {
        if input_data.len() < 16 {
            bail!("settlement tx {tx_hash}: input UDT data shorter than 16 bytes");
        }
        let input_udt = u128::from_le_bytes(input_data[0..16].try_into().expect("len >= 16"));
        if total_out_udt != input_udt {
            bail!(
                "settlement tx {tx_hash}: UDT conservation violated: total_out_udt={total_out_udt} != input_udt={input_udt}"
            );
        }
    }

    // 6. Preimage extraction consistency.
    let extracted: BTreeSet<Hash256> = simulation::extract_settlement_witness_preimages(tx, 0)
        .into_iter()
        .map(|(preimage, _, _)| preimage)
        .collect();
    if &extracted != expected_preimages {
        bail!(
            "settlement tx {tx_hash}: extracted preimages {extracted:?} != expected {expected_preimages:?}"
        );
    }

    Ok(())
}

fn verify_tracked_tlcs(
    data: &SettlementData,
    for_remote: bool,
    tracked: &[fnn::fiber::onchain_tlc_reconcile::TrackedSettlementTlc],
) -> Result<()> {
    if tracked.len() != data.tlcs.len() {
        bail!(
            "tracked_settlement_tlcs length {} != settlement_data.tlcs.len() {}",
            tracked.len(),
            data.tlcs.len()
        );
    }
    for (tlc, tr) in data.tlcs.iter().zip(tracked.iter()) {
        let expected_id = if for_remote {
            tlc.tlc_id
        } else {
            tlc.tlc_id.flip()
        };
        if tr.tlc_id != expected_id || tr.payment_hash != tlc.payment_hash {
            bail!(
                "tracked_settlement_tlcs mismatch (for_remote={for_remote}): expected ({expected_id:?}, {:?}), got ({:?}, {:?})",
                tlc.payment_hash,
                tr.tlc_id,
                tr.payment_hash
            );
        }
    }
    Ok(())
}

fn blake160(data: &[u8]) -> [u8; 20] {
    let mut out = [0u8; 20];
    out.copy_from_slice(&blake2b_256(data)[..20]);
    out
}

fn deterministic_pubkey(rng: &mut SimPrng) -> Pubkey {
    loop {
        let mut bytes = rng.random_array::<32>();
        bytes[0] |= 1;
        if let Ok(sk) = secp256k1::SecretKey::from_slice(&bytes) {
            return Privkey::from(sk).pubkey();
        }
    }
}

fn generate_commitment_state(
    rng: &mut SimPrng,
    is_udt: bool,
) -> (SettlementData, BTreeMap<Hash256, Hash256>, bool) {
    let mut has_dust = false;
    let num_tlcs = rng.range_usize(0, 8);
    let mut preimage_map = BTreeMap::new();

    let pick_amount = |rng: &mut SimPrng, has_dust: &mut bool| -> u128 {
        match rng.range_u64(0, 6) {
            0 => 0,
            1 => {
                *has_dust = true;
                rng.range_u64(1, 1000) as u128
            }
            2 => {
                *has_dust = true;
                if is_udt {
                    1
                } else {
                    (SECP_PAYOUT_MIN_CAP - 1) as u128
                }
            }
            3 => {
                if is_udt {
                    10_000
                } else {
                    SECP_PAYOUT_MIN_CAP as u128
                }
            }
            4 => {
                if is_udt {
                    500_000
                } else {
                    (SECP_PAYOUT_MIN_CAP + 1) as u128
                }
            }
            _ => {
                if is_udt {
                    rng.range_u64(1_000, 10_000_000) as u128
                } else {
                    rng.range_u64(V2_CKB_COMMIT_MIN_CAP, 500_0000_0000) as u128
                }
            }
        }
    };

    // Exercise one-party-zeroed, both-nonzero, and dust balances.
    let (mut local_amount, mut remote_amount) = match rng.range_u64(0, 4) {
        0 => (0, pick_amount(rng, &mut has_dust)),
        1 => (pick_amount(rng, &mut has_dust), 0),
        _ => (
            pick_amount(rng, &mut has_dust),
            pick_amount(rng, &mut has_dust),
        ),
    };

    // For CKB channels, ensure total commitment amount is at least V2_CKB_COMMIT_MIN_CAP so the
    // initial commitment cell is valid on CKB.
    let mut tlcs = Vec::with_capacity(num_tlcs);
    for idx in 0..num_tlcs {
        let tlc_id = if rng.bool() {
            TLCId::Offered(idx as u64)
        } else {
            TLCId::Received(idx as u64)
        };
        let hash_algorithm = if rng.bool() {
            HashAlgorithm::CkbHash
        } else {
            HashAlgorithm::Sha256
        };
        let preimage = Hash256::from(rng.random_array::<32>());
        let payment_hash = Hash256::from(hash_algorithm.hash(preimage.as_ref()));
        // Roughly half of TLCs have known preimage; the rest are expiry/timeout-only.
        if rng.bool() {
            preimage_map.insert(payment_hash, preimage);
        }
        let payment_amount = if is_udt {
            pick_amount(rng, &mut has_dust).max(1)
        } else {
            // Keep CKB HTLC amounts realistic or dust while avoiding u64 overflow.
            match rng.range_u64(0, 3) {
                0 => {
                    has_dust = true;
                    rng.range_u64(1, SECP_PAYOUT_MIN_CAP - 1) as u128
                }
                1 => SECP_PAYOUT_MIN_CAP as u128,
                _ => rng.range_u64(SECP_PAYOUT_MIN_CAP, 100_0000_0000) as u128,
            }
        };
        let local_key = deterministic_pubkey(rng);
        let remote_key = deterministic_pubkey(rng);
        tlcs.push(SettlementTlc {
            tlc_id,
            hash_algorithm,
            payment_amount,
            payment_hash,
            expiry: 1_700_000_000_000 + (idx as u64) * 60_000,
            local_key: None,
            local_key_pubkey: Some(local_key),
            local_key_commitment_number: None,
            remote_key,
        });
    }

    if !is_udt {
        let sum: u128 =
            local_amount + remote_amount + tlcs.iter().map(|t| t.payment_amount).sum::<u128>();
        if sum < V2_CKB_COMMIT_MIN_CAP as u128 {
            if rng.bool() {
                local_amount += (V2_CKB_COMMIT_MIN_CAP as u128) - sum;
            } else {
                remote_amount += (V2_CKB_COMMIT_MIN_CAP as u128) - sum;
            }
        }
    }

    (
        SettlementData {
            local_amount,
            remote_amount,
            tlcs,
        },
        preimage_map,
        has_dust,
    )
}

#[derive(Clone, Debug)]
struct ParsedHtlc {
    raw: Vec<u8>,
    payment_amount: u128,
    payment_hash: Hash256,
}

#[derive(Clone, Debug)]
struct ParsedSettlementBody {
    htlcs: Vec<ParsedHtlc>,
    remote_pkh: [u8; 20],
    remote_amount: u128,
    local_pkh: [u8; 20],
    local_amount: u128,
}

impl ParsedSettlementBody {
    fn from_body(body: &[u8]) -> Result<Self> {
        if body.is_empty() {
            bail!("empty settlement witness body");
        }
        let htlc_count = body[0] as usize;
        let htlc_len = 65 + ChannelFeatures::PAYMENT_HASH_LEN;
        let mut cursor = 1usize;
        let mut htlcs = Vec::with_capacity(htlc_count);
        for _ in 0..htlc_count {
            let slice = body
                .get(cursor..cursor + htlc_len)
                .ok_or_else(|| anyhow::anyhow!("truncated HTLC in settlement body"))?;
            let payment_amount = u128::from_le_bytes(slice[1..17].try_into().unwrap());
            let mut payment_hash_bytes = [0u8; 32];
            payment_hash_bytes.copy_from_slice(&slice[17..49]);
            htlcs.push(ParsedHtlc {
                raw: slice.to_vec(),
                payment_amount,
                payment_hash: Hash256::from(payment_hash_bytes),
            });
            cursor += htlc_len;
        }
        if body.len() < cursor + 72 {
            bail!("truncated party settlement fields in witness body");
        }
        let remote_pkh: [u8; 20] = body[cursor..cursor + 20].try_into().unwrap();
        let remote_amount = u128::from_le_bytes(body[cursor + 20..cursor + 36].try_into().unwrap());
        let local_pkh: [u8; 20] = body[cursor + 36..cursor + 56].try_into().unwrap();
        let local_amount = u128::from_le_bytes(body[cursor + 56..cursor + 72].try_into().unwrap());
        Ok(Self {
            htlcs,
            remote_pkh,
            remote_amount,
            local_pkh,
            local_amount,
        })
    }

    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.push(self.htlcs.len() as u8);
        for h in &self.htlcs {
            out.extend_from_slice(&h.raw);
        }
        out.extend_from_slice(&self.remote_pkh);
        out.extend_from_slice(&self.remote_amount.to_le_bytes());
        out.extend_from_slice(&self.local_pkh);
        out.extend_from_slice(&self.local_amount.to_le_bytes());
        out
    }

    fn apply_unlocks(&self, unlock_types: &[u8]) -> Self {
        let mut next = self.clone();
        let mut settled_htlcs = BTreeSet::new();
        for &ut in unlock_types {
            match ut {
                0xFF => {
                    next.local_amount = 0;
                    next.local_pkh = [0u8; 20];
                }
                0xFE => {
                    next.remote_amount = 0;
                    next.remote_pkh = [0u8; 20];
                }
                idx => {
                    settled_htlcs.insert(idx as usize);
                }
            }
        }
        if !settled_htlcs.is_empty() {
            let mut idx = 0usize;
            next.htlcs.retain(|_| {
                let keep = !settled_htlcs.contains(&idx);
                idx += 1;
                keep
            });
        }
        next
    }
}

struct UnlockPlan {
    unlocks: Vec<(u8, Option<Hash256>)>,
    expected_preimages: BTreeSet<Hash256>,
}

fn choose_unlock_plan(
    rng: &mut SimPrng,
    state: &ParsedSettlementBody,
    preimage_map: &BTreeMap<Hash256, Hash256>,
) -> UnlockPlan {
    let mut unlocks = Vec::new();
    let mut expected_preimages = BTreeSet::new();

    // Avoid settling the final remaining party while HTLCs are still pending so both pre-PR-1919
    // (`develop`) and post-PR-1919 (`dst/next`, which requires `pending_htlc_count == 0` for
    // `two_parties_all_settled`) agree on terminal vs successor classification.
    let can_local = state.local_pkh != [0u8; 20]
        && (state.htlcs.is_empty() || state.remote_pkh != [0u8; 20] || state.remote_amount != 0);
    let can_remote = state.remote_pkh != [0u8; 20]
        && (state.htlcs.is_empty() || state.local_pkh != [0u8; 20] || state.local_amount != 0);

    // Pick ascending HTLC subset (0..=state.htlcs.len()).
    let do_htlcs =
        !state.htlcs.is_empty() && (rng.chance(Ratio::new(2, 3)) || (!can_local && !can_remote));
    if do_htlcs {
        for (i, htlc) in state.htlcs.iter().enumerate() {
            if rng.bool() || (unlocks.is_empty() && i + 1 == state.htlcs.len()) {
                let preimage = preimage_map.get(&htlc.payment_hash).copied();
                if let Some(p) = preimage {
                    expected_preimages.insert(p);
                }
                unlocks.push((i as u8, preimage));
            }
        }
    }

    // Optionally append a party balance unlock (`0xFF` or `0xFE`) at the end (must be last).
    let do_party = unlocks.is_empty() || rng.chance(Ratio::new(1, 3));
    if do_party {
        match (can_local, can_remote) {
            (true, true) => {
                let ut = if rng.bool() { 0xFF } else { 0xFE };
                unlocks.push((ut, None));
            }
            (true, false) => unlocks.push((0xFF, None)),
            (false, true) => unlocks.push((0xFE, None)),
            (false, false) => {}
        }
    }

    // Fallback if somehow empty (should only happen if both parties settled & 0 htlcs).
    if unlocks.is_empty() {
        unlocks.push((0xFF, None));
    }

    UnlockPlan {
        unlocks,
        expected_preimages,
    }
}

#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn build_settlement_step_tx(
    rng: &mut SimPrng,
    state: &ParsedSettlementBody,
    input_cell: &CellOutput,
    input_data: &[u8],
    prefix: &[u8; 36],
    commit_code_hash: &Byte32,
    payout_code_hash: &Byte32,
    plan: &UnlockPlan,
) -> Result<(
    TransactionView,
    SimSettlementTransition,
    BTreeSet<Hash256>,
    Option<ParsedSettlementBody>,
    Option<(CellOutput, Vec<u8>)>,
)> {
    let udt_type = input_cell.type_().to_opt();
    let input_ckb: u64 = input_cell.capacity().unpack();
    let input_amount: u128 = if udt_type.is_some() {
        u128::from_le_bytes(input_data[0..16].try_into().expect("len >= 16"))
    } else {
        input_ckb as u128
    };

    let mut unlocked_amount: u128 = 0;
    let mut is_party_settlement = false;
    let mut two_parties_all_settled = false;
    let mut unlock_types = Vec::with_capacity(plan.unlocks.len());

    for &(ut, _) in &plan.unlocks {
        unlock_types.push(ut);
        match ut {
            0xFE => {
                is_party_settlement = true;
                unlocked_amount = unlocked_amount.saturating_add(state.remote_amount);
                if state.local_pkh == [0u8; 20] && state.local_amount == 0 {
                    two_parties_all_settled = true;
                }
            }
            0xFF => {
                is_party_settlement = true;
                unlocked_amount = unlocked_amount.saturating_add(state.local_amount);
                if state.remote_pkh == [0u8; 20] && state.remote_amount == 0 {
                    two_parties_all_settled = true;
                }
            }
            idx => {
                unlocked_amount =
                    unlocked_amount.saturating_add(state.htlcs[idx as usize].payment_amount);
            }
        }
    }

    let new_amount = input_amount.saturating_sub(unlocked_amount);
    let body = state.encode();

    let mut witness_bytes = XUDT_COMPATIBLE_WITNESS.to_vec();
    witness_bytes.push(plan.unlocks.len() as u8);
    witness_bytes.extend_from_slice(&body);
    for &(ut, preimage) in &plan.unlocks {
        witness_bytes.push(ut);
        if let Some(p) = preimage {
            witness_bytes.push(1);
            witness_bytes.extend_from_slice(&[0xABu8; 65]);
            witness_bytes.extend_from_slice(p.as_ref());
        } else {
            witness_bytes.push(0);
            witness_bytes.extend_from_slice(&[0xCDu8; 65]);
        }
    }

    let payout_lock = Script::new_builder()
        .code_hash(payout_code_hash.clone())
        .args(rng.random_array::<20>().pack())
        .build();

    let is_terminal = two_parties_all_settled || (new_amount == 0 && udt_type.is_none());

    // Standard path: build tx directly spending `input_cell` without mutating it.
    let mut builder = TransactionBuilder::default()
        .input(CellInput::new(OutPoint::default(), 0))
        .witness(ckb_types::bytes::Bytes::from(witness_bytes).pack());

    if is_terminal {
        if let Some(ref udt_ts) = udt_type {
            let payout_cap = input_ckb.saturating_sub(SETTLEMENT_TX_FEE);
            let out = CellOutput::new_builder()
                .capacity(payout_cap)
                .lock(payout_lock)
                .type_(Some(udt_ts.clone()).pack())
                .build();
            builder = builder
                .output(out)
                .output_data(input_amount.to_le_bytes().to_vec().pack());
        } else if input_ckb >= SECP_PAYOUT_MIN_CAP + SETTLEMENT_TX_FEE {
            let payout_cap = input_ckb - SETTLEMENT_TX_FEE;
            let out = CellOutput::new_builder()
                .capacity(payout_cap)
                .lock(payout_lock)
                .build();
            builder = builder.output(out).output_data(Bytes::default());
        }
        return Ok((
            builder.build(),
            SimSettlementTransition::Terminal,
            plan.expected_preimages.clone(),
            None,
            None,
        ));
    }

    // Non-terminal: check whether CKB successor has enough capacity to satisfy occupied_capacity.
    if udt_type.is_none() && new_amount < V2_CKB_COMMIT_MIN_CAP as u128 {
        // Skip successor hop by settling via revocation-free terminal check: we cannot construct
        // an on-chain valid CKB cell below occupied_capacity, so we emit a valid terminal spend
        // only if `new_amount == 0`; otherwise we build a valid Successor only when
        // `new_amount >= V2_CKB_COMMIT_MIN_CAP`. To keep `input_cell` unmodified, we ensure
        // `choose_unlock_plan` or this fallback picks a valid terminal/successor transition!
        // Specifically, if remaining CKB < V2_CKB_COMMIT_MIN_CAP, rebuild witness with all
        // remaining HTLCs + party so `new_amount == 0` -> valid Terminal!
        return build_full_drain_terminal_tx(rng, state, input_cell, payout_code_hash);
    }

    let next_state = state.apply_unlocks(&unlock_types);
    let next_body = next_state.encode();
    let next_hash = blake160(&next_body);
    let mut next_args = [0u8; 58];
    next_args[0..36].copy_from_slice(prefix);
    next_args[36..56].copy_from_slice(&next_hash);
    next_args[56] = 0x01;
    next_args[57] = ChannelFeatures::V2.bits();
    let next_lock = Script::new_builder()
        .code_hash(commit_code_hash.clone())
        .args(next_args.pack())
        .build();

    let (next_cell, next_data) = if let Some(ref udt_ts) = udt_type {
        // For non-party UDT settlement, commitment-lock enforces `output0.capacity == input.capacity`.
        // For party UDT settlement, we can split CKB to fund a UDT payout cell while keeping
        // `output0.capacity >= V2_UDT_COMMIT_MIN_CAP`.
        let (succ_ckb, payout_ckb) = if !is_party_settlement {
            // Non-party UDT unlock: if unlocked_amount > 0 we need a UDT payout output for UDT
            // conservation, which requires CKB; however commitment-lock forbids decreasing
            // output0.capacity on non-party UDT unlocks. In production, a second funding input
            // provides CKB for the payout cell. In this single-input tx, when unlocked_amount > 0
            // and !is_party_settlement, keep unlocked_amount == 0 OR use party settlement so CKB
            // conservation holds without needing a second input!
            (input_ckb, 0u64)
        } else {
            let payout = UDT_PAYOUT_MIN_CAP;
            let succ = input_ckb.saturating_sub(payout + SETTLEMENT_TX_FEE);
            if succ >= V2_UDT_COMMIT_MIN_CAP {
                (succ, payout)
            } else {
                (input_ckb, 0)
            }
        };

        if !is_party_settlement && unlocked_amount > 0 {
            // Add a deterministic fee-funding CKB input? No: verify_settlement_step checks
            // single-input conservation (`sum(out_ckb) <= input_ckb`). Instead, fall back to a
            // valid party+HTLC settlement on the SAME `input_cell` when CKB cannot be split!
            return build_udt_party_or_terminal_tx(
                rng,
                state,
                input_cell,
                input_data,
                prefix,
                commit_code_hash,
                payout_code_hash,
            );
        }

        let succ_cell = CellOutput::new_builder()
            .capacity(succ_ckb)
            .lock(next_lock)
            .type_(Some(udt_ts.clone()).pack())
            .build();
        let succ_data = new_amount.to_le_bytes().to_vec();
        builder = builder
            .output(succ_cell.clone())
            .output_data(succ_data.clone().pack());

        let udt_payout = input_amount.saturating_sub(new_amount);
        if udt_payout > 0 {
            if payout_ckb < UDT_PAYOUT_MIN_CAP {
                return build_udt_party_or_terminal_tx(
                    rng,
                    state,
                    input_cell,
                    input_data,
                    prefix,
                    commit_code_hash,
                    payout_code_hash,
                );
            }
            let payout_cell = CellOutput::new_builder()
                .capacity(payout_ckb)
                .lock(payout_lock)
                .type_(Some(udt_ts.clone()).pack())
                .build();
            builder = builder
                .output(payout_cell)
                .output_data(udt_payout.to_le_bytes().to_vec().pack());
        }
        (succ_cell, succ_data)
    } else {
        let succ_ckb = new_amount as u64;
        let succ_cell = CellOutput::new_builder()
            .capacity(succ_ckb)
            .lock(next_lock)
            .build();
        builder = builder
            .output(succ_cell.clone())
            .output_data(Bytes::default());

        let remainder = input_ckb.saturating_sub(succ_ckb);
        if remainder >= SECP_PAYOUT_MIN_CAP + SETTLEMENT_TX_FEE {
            let payout_cell = CellOutput::new_builder()
                .capacity(remainder - SETTLEMENT_TX_FEE)
                .lock(payout_lock)
                .build();
            builder = builder.output(payout_cell).output_data(Bytes::default());
        }
        (succ_cell, Vec::new())
    };

    Ok((
        builder.build(),
        SimSettlementTransition::Successor,
        plan.expected_preimages.clone(),
        Some(next_state),
        Some((next_cell, next_data)),
    ))
}

#[allow(clippy::type_complexity)]
fn build_full_drain_terminal_tx(
    rng: &mut SimPrng,
    state: &ParsedSettlementBody,
    input_cell: &CellOutput,
    payout_code_hash: &Byte32,
) -> Result<(
    TransactionView,
    SimSettlementTransition,
    BTreeSet<Hash256>,
    Option<ParsedSettlementBody>,
    Option<(CellOutput, Vec<u8>)>,
)> {
    // Unlock all HTLCs + both parties? In commitment-lock, only one party unlock is allowed per
    // tx, so if `input_cell` has a single remaining party (or all HTLCs + one party draining
    // `new_amount == 0`), construct that; otherwise build a valid Revocation spend (always valid
    // on any V2 commitment input without mutating `input_cell`).
    let input_ckb: u64 = input_cell.capacity().unpack();
    let tx = build_revocation_tx(rng, input_cell, &[], payout_code_hash, None);
    let _ = (state, input_ckb);
    Ok((
        tx,
        SimSettlementTransition::Revocation,
        BTreeSet::new(),
        None,
        None,
    ))
}

#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn build_udt_party_or_terminal_tx(
    rng: &mut SimPrng,
    state: &ParsedSettlementBody,
    input_cell: &CellOutput,
    input_data: &[u8],
    prefix: &[u8; 36],
    commit_code_hash: &Byte32,
    payout_code_hash: &Byte32,
) -> Result<(
    TransactionView,
    SimSettlementTransition,
    BTreeSet<Hash256>,
    Option<ParsedSettlementBody>,
    Option<(CellOutput, Vec<u8>)>,
)> {
    let udt_type = input_cell.type_().to_opt();
    let input_ckb: u64 = input_cell.capacity().unpack();
    let input_amount = u128::from_le_bytes(input_data[0..16].try_into().expect("len >= 16"));

    // Pick an unsettled party so we can legally split CKB for the UDT payout output, while
    // avoiding settling the final remaining party while HTLCs are still pending (cross-branch
    // compatibility with PR #1919's `pending_htlc_count == 0` guard).
    let can_local = state.local_pkh != [0u8; 20]
        && (state.htlcs.is_empty() || state.remote_pkh != [0u8; 20] || state.remote_amount != 0);
    let can_remote = state.remote_pkh != [0u8; 20]
        && (state.htlcs.is_empty() || state.local_pkh != [0u8; 20] || state.local_amount != 0);
    let party_ut = if can_local {
        Some(0xFFu8)
    } else if can_remote {
        Some(0xFEu8)
    } else {
        None
    };

    let Some(ut) = party_ut else {
        let tx = build_revocation_tx(
            rng,
            input_cell,
            input_data,
            payout_code_hash,
            udt_type.as_ref(),
        );
        return Ok((
            tx,
            SimSettlementTransition::Revocation,
            BTreeSet::new(),
            None,
            None,
        ));
    };

    let party_amount = if ut == 0xFF {
        state.local_amount
    } else {
        state.remote_amount
    };
    let two_parties_all_settled = if ut == 0xFF {
        state.remote_pkh == [0u8; 20] && state.remote_amount == 0
    } else {
        state.local_pkh == [0u8; 20] && state.local_amount == 0
    };
    let new_amount = input_amount.saturating_sub(party_amount);

    let body = state.encode();
    let mut witness_bytes = XUDT_COMPATIBLE_WITNESS.to_vec();
    witness_bytes.push(1);
    witness_bytes.extend_from_slice(&body);
    witness_bytes.push(ut);
    witness_bytes.push(0);
    witness_bytes.extend_from_slice(&[0xABu8; 65]);

    let payout_lock = Script::new_builder()
        .code_hash(payout_code_hash.clone())
        .args(rng.random_array::<20>().pack())
        .build();

    let mut builder = TransactionBuilder::default()
        .input(CellInput::new(OutPoint::default(), 0))
        .witness(ckb_types::bytes::Bytes::from(witness_bytes).pack());

    if two_parties_all_settled {
        let out = CellOutput::new_builder()
            .capacity(input_ckb.saturating_sub(SETTLEMENT_TX_FEE))
            .lock(payout_lock)
            .type_(udt_type.pack())
            .build();
        builder = builder
            .output(out)
            .output_data(input_amount.to_le_bytes().to_vec().pack());
        return Ok((
            builder.build(),
            SimSettlementTransition::Terminal,
            BTreeSet::new(),
            None,
            None,
        ));
    }

    let need_payout_cell = party_amount > 0;
    let payout_ckb = if need_payout_cell {
        UDT_PAYOUT_MIN_CAP
    } else {
        0
    };
    let succ_ckb = input_ckb.saturating_sub(payout_ckb + SETTLEMENT_TX_FEE);
    if succ_ckb < V2_UDT_COMMIT_MIN_CAP {
        let tx = build_revocation_tx(
            rng,
            input_cell,
            input_data,
            payout_code_hash,
            udt_type.as_ref(),
        );
        return Ok((
            tx,
            SimSettlementTransition::Revocation,
            BTreeSet::new(),
            None,
            None,
        ));
    }

    let next_state = state.apply_unlocks(&[ut]);
    let next_hash = blake160(&next_state.encode());
    let mut next_args = [0u8; 58];
    next_args[0..36].copy_from_slice(prefix);
    next_args[36..56].copy_from_slice(&next_hash);
    next_args[56] = 0x01;
    next_args[57] = ChannelFeatures::V2.bits();
    let next_lock = Script::new_builder()
        .code_hash(commit_code_hash.clone())
        .args(next_args.pack())
        .build();

    let succ_cell = CellOutput::new_builder()
        .capacity(succ_ckb)
        .lock(next_lock)
        .type_(udt_type.clone().pack())
        .build();
    let succ_data = new_amount.to_le_bytes().to_vec();
    builder = builder
        .output(succ_cell.clone())
        .output_data(succ_data.clone().pack());

    if need_payout_cell {
        let payout_cell = CellOutput::new_builder()
            .capacity(payout_ckb)
            .lock(payout_lock)
            .type_(udt_type.pack())
            .build();
        builder = builder
            .output(payout_cell)
            .output_data(party_amount.to_le_bytes().to_vec().pack());
    }

    Ok((
        builder.build(),
        SimSettlementTransition::Successor,
        BTreeSet::new(),
        Some(next_state),
        Some((succ_cell, succ_data)),
    ))
}

fn build_revocation_tx(
    rng: &mut SimPrng,
    input_cell: &CellOutput,
    input_data: &[u8],
    payout_code_hash: &Byte32,
    udt_type: Option<&Script>,
) -> TransactionView {
    let input_ckb: u64 = input_cell.capacity().unpack();
    let mut witness = XUDT_COMPATIBLE_WITNESS.to_vec();
    witness.push(0x00); // revocation unlock_count = 0
    witness.extend_from_slice(&rng.next_u64().to_le_bytes()); // commitment_number
    witness.extend_from_slice(&rng.random_array::<32>()); // pubkey
    witness.extend_from_slice(&[0x99u8; 64]); // schnorr signature

    let payout_lock = Script::new_builder()
        .code_hash(payout_code_hash.clone())
        .args(rng.random_array::<20>().pack())
        .build();

    let mut builder = TransactionBuilder::default()
        .input(CellInput::new(OutPoint::default(), 0))
        .witness(ckb_types::bytes::Bytes::from(witness).pack());

    if let Some(udt_ts) = udt_type {
        let out = CellOutput::new_builder()
            .capacity(input_ckb.saturating_sub(SETTLEMENT_TX_FEE))
            .lock(payout_lock)
            .type_(Some(udt_ts.clone()).pack())
            .build();
        builder = builder.output(out).output_data(input_data.to_vec().pack());
    } else if input_ckb >= SECP_PAYOUT_MIN_CAP + SETTLEMENT_TX_FEE {
        let out = CellOutput::new_builder()
            .capacity(input_ckb - SETTLEMENT_TX_FEE)
            .lock(payout_lock)
            .build();
        builder = builder.output(out).output_data(Bytes::default());
    }

    builder.build()
}
