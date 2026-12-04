//! CPFP + child-RBF fee sweeper for unconfirmed on-chain CKB transactions.
//!
//! Modelled after LND's `sweep` subsystem (`UtxoSweeper` / `TxBumper` / `FeeFunction`),
//! this module tracks unconfirmed parent transactions (watchtower revocations/settlements,
//! channel funding transactions, cooperative shutdown transactions, and future commitment
//! anchors) that contain a spendable pure-CKB output belonging to this node's local wallet.
//!
//! When a tracked parent transaction remains unconfirmed past the configured bump interval,
//! the sweeper appends a CPFP child transaction spending that output with a higher effective
//! package fee rate. On subsequent bumps, it replaces the previous child transaction via
//! CKB RBF (honoring `min_replace_fee` from `get_transaction`) rather than chaining unbounded
//! descendants, keeping the parent transaction hash completely unchanged.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use anyhow::anyhow;
use ckb_hash::new_blake2b;
use ckb_jsonrpc_types::Status;
use ckb_sdk::{
    rpc::ckb_indexer::SearchMode,
    traits::{CellCollector, CellQueryOptions, PrimaryScriptType, ValueRangeOption},
    CkbRpcAsyncClient, RpcError,
};
use ckb_types::{
    bytes::Bytes,
    core::{Capacity, TransactionView},
    packed::{CellDep, CellInput, CellOutput, OutPoint, Script, Transaction, WitnessArgs},
    prelude::*,
};
use fiber_types::Hash256;
use ractor::{Actor, ActorProcessingErr, ActorRef};
use serde::{Deserialize, Serialize};
use strum::AsRefStr;
use tracing::{debug, error, info, warn};

use super::{
    config::{new_default_cell_collector, CkbConfig},
    contracts::{get_cell_deps, get_script_by_contract, Contract},
    held_cells::{self, Taker, TakingCollector},
    signer::LocalSigner,
};

#[cfg(test)]
mod tests;

const ACTOR_HANDLE_WARN_THRESHOLD_MS: u64 = 15_000;
const FALLBACK_MIN_FEE_RATE: u64 = 1000;
const MAX_EXTRA_FEE_COLLECT_ROUNDS: usize = 8;

/// An extra local wallet cell added to a CPFP child transaction when the parent's
/// bumpable output alone does not have enough excess capacity to cover the target fee.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtraFeeInput {
    pub tx_hash: Hash256,
    pub index: u32,
    pub capacity: u64,
}

impl ExtraFeeInput {
    pub fn out_point(&self) -> OutPoint {
        OutPoint::new(self.tx_hash.into(), self.index)
    }
}

/// Resolves a previous transaction by hash so extra wallet fee inputs can be verified
/// against the transaction referenced by `out_point.tx_hash()` before signing.
#[async_trait::async_trait]
pub trait ExtraInputTxResolver {
    async fn get_transaction(
        &self,
        tx_hash: &Hash256,
    ) -> Result<Option<TransactionView>, anyhow::Error>;
}

#[async_trait::async_trait]
impl ExtraInputTxResolver for CkbRpcAsyncClient {
    async fn get_transaction(
        &self,
        tx_hash: &Hash256,
    ) -> Result<Option<TransactionView>, anyhow::Error> {
        let res = self
            .get_transaction((*tx_hash).into())
            .await
            .map_err(|err| anyhow!("failed to fetch transaction {tx_hash}: {err}"))?;
        let Some(tx_with_status) = res else {
            return Ok(None);
        };
        let Some(tx_view) = tx_with_status.transaction else {
            return Ok(None);
        };
        let packed: Transaction = match tx_view.inner {
            ckb_jsonrpc_types::Either::Left(tx_view) => tx_view.inner.into(),
            ckb_jsonrpc_types::Either::Right(bytes) => Transaction::from_slice(bytes.as_bytes())
                .map_err(|err| anyhow!("failed to decode transaction {tx_hash}: {err}"))?,
        };
        Ok(Some(packed.into_view()))
    }
}

/// Verify that an extra wallet fee input matches the actual output in the transaction
/// whose computed hash equals `expected.tx_hash`, with matching index, capacity, local lock,
/// absent type script, and empty output data.
pub async fn verify_extra_fee_input<R: ExtraInputTxResolver>(
    expected: &ExtraFeeInput,
    local_lock_script: &Script,
    tx_resolver: &R,
) -> Result<(), anyhow::Error> {
    let prev_tx = tx_resolver
        .get_transaction(&expected.tx_hash)
        .await?
        .ok_or_else(|| {
            anyhow!(
                "extra fee input transaction {} not found when verifying outpoint index {}",
                expected.tx_hash,
                expected.index
            )
        })?;
    let actual_tx_hash: Hash256 = prev_tx.hash().into();
    if actual_tx_hash != expected.tx_hash {
        return Err(anyhow!(
            "extra fee input transaction hash mismatch: expected {}, got {}",
            expected.tx_hash,
            actual_tx_hash
        ));
    }
    let idx = usize::try_from(expected.index)
        .map_err(|_| anyhow!("extra fee input index {} out of range", expected.index))?;
    let output = prev_tx.outputs().get(idx).ok_or_else(|| {
        anyhow!(
            "extra fee input outpoint {}:{} does not exist in transaction",
            expected.tx_hash,
            expected.index
        )
    })?;
    let output_data = prev_tx.outputs_data().get(idx).ok_or_else(|| {
        anyhow!(
            "extra fee input outpoint {}:{} missing output_data in transaction",
            expected.tx_hash,
            expected.index
        )
    })?;
    let actual_capacity: u64 = output.capacity().unpack();
    if actual_capacity != expected.capacity {
        return Err(anyhow!(
            "extra fee input {}:{} capacity mismatch: claimed {}, actual {}",
            expected.tx_hash,
            expected.index,
            expected.capacity,
            actual_capacity
        ));
    }
    if output.lock() != *local_lock_script {
        return Err(anyhow!(
            "extra fee input {}:{} lock script does not match local wallet lock",
            expected.tx_hash,
            expected.index
        ));
    }
    if output.type_().is_some() {
        return Err(anyhow!(
            "extra fee input {}:{} unexpectedly has a type script",
            expected.tx_hash,
            expected.index
        ));
    }
    if !output_data.raw_data().is_empty() {
        return Err(anyhow!(
            "extra fee input {}:{} unexpectedly has non-empty output data",
            expected.tx_hash,
            expected.index
        ));
    }
    Ok(())
}

/// State of the latest CPFP child transaction broadcast for a [`BumpTarget`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChildBumpState {
    pub tx_hash: Hash256,
    pub fee: u64,
    pub size: u64,
    pub extra_fee_inputs: Vec<ExtraFeeInput>,
    pub sent_at_ms: u64,
}

/// Persisted record of an unconfirmed parent transaction eligible for CPFP fee bumping.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BumpTarget {
    pub parent_tx_hash: Hash256,
    pub parent_size: u64,
    pub parent_fee: Option<u64>,
    pub bump_output_index: u32,
    pub bump_output_capacity: u64,
    /// Optional watched parent input (e.g. a commitment cell outpoint for watchtower txs)
    /// used to detect that an in-flight transaction already exists for the same input.
    pub tracked_input: Option<(Hash256, u32)>,
    pub registered_at_ms: u64,
    pub bump_count: u32,
    pub current_child: Option<ChildBumpState>,
}

/// Error decoding a single persisted sweep record from storage.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BumpTargetDecodeError {
    /// Raw storage key (including prefix).
    pub key: Vec<u8>,
    /// Parsed parent transaction hash if the key suffix is a 32-byte hash.
    pub parent_tx_hash: Option<Hash256>,
    /// Human-readable decode error message.
    pub error: String,
}

/// Result of restoring persisted sweeper targets on startup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RestoredBumpTargets {
    pub valid: Vec<BumpTarget>,
    pub corrupted: Vec<BumpTargetDecodeError>,
}

/// Persistence interface for [`SweeperActor`].
pub trait SweeperStore {
    fn get_bump_target(&self, parent_tx_hash: &Hash256) -> Option<BumpTarget>;
    fn has_bump_target_key(&self, parent_tx_hash: &Hash256) -> bool {
        self.get_bump_target(parent_tx_hash).is_some()
    }
    fn insert_bump_target(&self, target: BumpTarget);
    fn delete_bump_target(&self, parent_tx_hash: &Hash256);
    fn try_get_all_bump_targets(&self) -> Vec<Result<BumpTarget, BumpTargetDecodeError>>;

    fn get_all_bump_targets(&self) -> Vec<BumpTarget> {
        self.try_get_all_bump_targets()
            .into_iter()
            .filter_map(|res| match res {
                Ok(target) => Some(target),
                Err(err) => {
                    error!(
                        parent_tx_hash = ?err.parent_tx_hash,
                        key = %hex::encode(&err.key),
                        error = %err.error,
                        "Failed to decode persisted CPFP sweeper target; retaining raw record for repair"
                    );
                    None
                }
            })
            .collect()
    }

    /// Return an active bump target whose `tracked_input` matches `out_point`, if any.
    fn find_bump_target_by_tracked_input(&self, out_point: &OutPoint) -> Option<BumpTarget> {
        let tx_hash: Hash256 = out_point.tx_hash().into();
        let index: u32 = out_point.index().unpack();
        self.get_all_bump_targets()
            .into_iter()
            .find(|target| target.tracked_input == Some((tx_hash, index)))
    }
}

/// Restore all readable persisted sweep targets, re-hold their active extra fee inputs,
/// and report any unreadable records without failing startup or deleting raw bytes.
pub fn restore_persisted_bump_targets<S: SweeperStore>(
    store: &S,
    now_ms: u64,
) -> RestoredBumpTargets {
    let mut valid = Vec::new();
    let mut corrupted = Vec::new();
    for entry in store.try_get_all_bump_targets() {
        match entry {
            Ok(target) => {
                if let Some(child) = &target.current_child {
                    held_cells::hold_for_sweeper(
                        child.extra_fee_inputs.iter().map(ExtraFeeInput::out_point),
                        now_ms,
                    );
                }
                valid.push(target);
            }
            Err(err) => {
                error!(
                    parent_tx_hash = ?err.parent_tx_hash,
                    key = %hex::encode(&err.key),
                    error = %err.error,
                    "Sweeper startup encountered unreadable sweep record; operating in degraded mode for this key and retaining raw bytes for repair"
                );
                corrupted.push(err);
            }
        }
    }
    if !valid.is_empty() {
        info!(
            count = valid.len(),
            corrupted_count = corrupted.len(),
            "Restored persisted CPFP sweeper targets"
        );
    }
    RestoredBumpTargets { valid, corrupted }
}

/// Find the best pure-CKB output in `tx` belonging to `local_lock_script` that can be
/// spent immediately by a CPFP child transaction.
///
/// Returns `(output_index, capacity)` of the largest matching output (no type script,
/// empty output data) so that CPFP can usually avoid pulling additional wallet cells.
pub fn find_bumpable_output(
    tx: &TransactionView,
    local_lock_script: &Script,
) -> Option<(u32, u64)> {
    tx.outputs()
        .into_iter()
        .enumerate()
        .filter_map(|(idx, output)| {
            let data_empty = tx
                .outputs_data()
                .get(idx)
                .is_none_or(|data| data.raw_data().is_empty());
            if output.lock() == *local_lock_script && output.type_().is_none() && data_empty {
                let capacity: u64 = output.capacity().unpack();
                let idx_u32 = u32::try_from(idx).ok()?;
                Some((idx_u32, capacity))
            } else {
                None
            }
        })
        .max_by_key(|&(_, capacity)| capacity)
}

/// Compute the required fee (in shannons) for the next CPFP child transaction.
///
/// Returns `None` if the effective package fee rate has already reached `max_fee_rate`,
/// or if CKB's `min_replace_fee` cannot be satisfied within `max_fee_rate`.
#[allow(clippy::too_many_arguments)]
pub fn compute_next_child_fee(
    parent_fee: u64,
    parent_size: u64,
    child_size: u64,
    prev_child: Option<(u64, u64)>,
    min_replace_fee: Option<u64>,
    min_pool_fee_rate: u64,
    bump_percent: u64,
    max_fee_rate: u64,
) -> Option<u64> {
    if parent_size == 0 || child_size == 0 || max_fee_rate == 0 {
        return None;
    }

    let parent_fee_128 = u128::from(parent_fee);
    let parent_size_128 = u128::from(parent_size);
    let child_size_128 = u128::from(child_size);
    let max_rate_128 = u128::from(max_fee_rate);

    let cur_pkg_rate = match prev_child {
        Some((prev_fee, prev_size)) if prev_size > 0 => {
            let total_fee = parent_fee_128.saturating_add(u128::from(prev_fee));
            let total_size = parent_size_128.saturating_add(u128::from(prev_size));
            total_fee.saturating_mul(1000).div_ceil(total_size)
        }
        _ => parent_fee_128
            .saturating_mul(1000)
            .div_ceil(parent_size_128),
    };

    if cur_pkg_rate >= max_rate_128 {
        return None;
    }

    let effective_bump = bump_percent.max(1);
    let bumped_rate = cur_pkg_rate
        .saturating_mul(100u128.saturating_add(u128::from(effective_bump)))
        .div_ceil(100)
        .max(cur_pkg_rate.saturating_add(1))
        .min(max_rate_128);

    let pkg_size = parent_size_128.saturating_add(child_size_128);
    let target_total_fee = bumped_rate.saturating_mul(pkg_size).div_ceil(1000);
    let max_total_fee = max_rate_128.saturating_mul(pkg_size).div_ceil(1000);

    let min_standalone_child_fee = u128::from(min_pool_fee_rate)
        .saturating_mul(child_size_128)
        .div_ceil(1000);

    let mut needed_child_fee = target_total_fee
        .saturating_sub(parent_fee_128)
        .max(min_standalone_child_fee);

    if let Some(mrf) = min_replace_fee {
        let mrf_128 = u128::from(mrf);
        if parent_fee_128.saturating_add(mrf_128) > max_total_fee {
            return None;
        }
        needed_child_fee = needed_child_fee.max(mrf_128);
    }

    if parent_fee_128.saturating_add(needed_child_fee) > max_total_fee {
        let capped = max_total_fee.saturating_sub(parent_fee_128);
        if capped < min_standalone_child_fee {
            return None;
        }
        if let Some(mrf) = min_replace_fee {
            if capped < u128::from(mrf) {
                return None;
            }
        }
        needed_child_fee = capped;
    }

    if needed_child_fee == 0 {
        return None;
    }

    u64::try_from(needed_child_fee).ok()
}

/// Sign a `secp256k1_blake160_sighash_all` lock group whose first input witness sits at
/// `witness_index`, preserving all other witness entries in `tx`.
pub fn sign_secp256k1_group_at_witness_index(
    tx: TransactionView,
    signer: &LocalSigner,
    witness_index: usize,
) -> TransactionView {
    let tx_data = tx.data();
    let placeholder = WitnessArgs::new_builder()
        .lock(Some(Bytes::from(vec![0u8; 65])).pack())
        .build();
    let placeholder_bytes = placeholder.as_bytes();

    let mut blake2b = new_blake2b();
    blake2b.update(tx_data.calc_tx_hash().as_slice());
    blake2b.update(&(placeholder_bytes.len() as u64).to_le_bytes());
    blake2b.update(&placeholder_bytes);
    let mut message = [0u8; 32];
    blake2b.finalize(&mut message);

    let sig = signer.sign_recoverable(&message);
    let signed_witness = WitnessArgs::new_builder()
        .lock(Some(Bytes::from(sig.to_vec())).pack())
        .build();

    let mut witnesses: Vec<ckb_types::packed::Bytes> = tx_data.witnesses().into_iter().collect();
    if witnesses.len() <= witness_index {
        witnesses.resize(witness_index + 1, ckb_types::packed::Bytes::default());
    }
    witnesses[witness_index] = signed_witness.as_bytes().pack();

    tx_data
        .as_advanced_builder()
        .set_witnesses(witnesses)
        .build()
}

/// Sign a CKB transaction whose inputs all belong to the same `secp256k1_blake160_sighash_all`
/// lock script group, placing the signature in `witness[0]`.
pub fn sign_secp256k1_group_tx(tx: TransactionView, signer: &LocalSigner) -> TransactionView {
    sign_secp256k1_group_at_witness_index(tx, signer, 0)
}

/// Attach local wallet pure-CKB fee inputs (`input[1..]`) and a change output (`output[1]`)
/// to a partial-sighash (`funding-lock` sighash v1) commitment transaction at broadcast time.
///
/// The pre-signed `input[0]`, `output[0]`, `outputs_data[0]`, and `witness[0]` (114B 2-of-2
/// Schnorr witness) are preserved verbatim; `witness[1]` is signed with `signer` for the
/// appended `Secp256k1Lock` fee inputs.
#[allow(clippy::too_many_arguments)]
pub async fn fund_commitment_tx_with_fee_inputs<C: CellCollector, R: ExtraInputTxResolver>(
    tx: TransactionView,
    fee_rate: u64,
    local_lock_script: &Script,
    secp_cell_deps: Vec<CellDep>,
    signer: &LocalSigner,
    cell_collector: &mut C,
    tx_resolver: &R,
) -> Result<(TransactionView, Vec<OutPoint>), anyhow::Error> {
    let change_output_template = CellOutput::new_builder()
        .lock(local_lock_script.clone())
        .build();
    let min_change_capacity = change_output_template
        .occupied_capacity(Capacity::shannons(0))
        .map_err(|err| anyhow!("failed to compute change occupied capacity: {err}"))?
        .as_u64();

    let placeholder_witness = WitnessArgs::new_builder()
        .lock(Some(Bytes::from(vec![0u8; 65])).pack())
        .build();

    let base_cell_deps: Vec<CellDep> = {
        let mut deps: Vec<CellDep> = tx.cell_deps().into_iter().collect();
        for dep in secp_cell_deps {
            if !deps.contains(&dep) {
                deps.push(dep);
            }
        }
        deps
    };
    let base_inputs: Vec<CellInput> = tx.inputs().into_iter().collect();
    let base_outputs: Vec<CellOutput> = tx.outputs().into_iter().collect();
    let base_outputs_data: Vec<ckb_types::packed::Bytes> = tx.outputs_data().into_iter().collect();
    let witness0 = tx
        .witnesses()
        .get(0)
        .ok_or_else(|| anyhow!("commitment tx missing witness[0]"))?;

    let mut seen_outpoints: HashSet<OutPoint> =
        base_inputs.iter().map(|i| i.previous_output()).collect();
    let mut fee_inputs: Vec<OutPoint> = Vec::new();
    let mut fee_inputs_capacity = 0u64;

    let assemble_unsigned = |extras: &[OutPoint], change_cap: u64| -> TransactionView {
        let mut builder = tx
            .data()
            .as_advanced_builder()
            .set_cell_deps(base_cell_deps.clone())
            .set_inputs(base_inputs.clone())
            .set_outputs(base_outputs.clone())
            .set_outputs_data(base_outputs_data.clone())
            .set_witnesses(vec![
                witness0.clone(),
                placeholder_witness.as_bytes().pack(),
            ]);
        for op in extras {
            builder = builder.input(CellInput::new_builder().previous_output(op.clone()).build());
        }
        builder
            .output(
                change_output_template
                    .clone()
                    .as_builder()
                    .capacity(change_cap)
                    .build(),
            )
            .output_data(Bytes::default().pack())
            .build()
    };

    for _ in 0..=MAX_EXTRA_FEE_COLLECT_ROUNDS {
        let probe_tx = assemble_unsigned(&fee_inputs, min_change_capacity);
        let tx_size = u64::try_from(probe_tx.data().serialized_size_in_block())
            .map_err(|_| anyhow!("funded commitment tx size does not fit into u64"))?;
        let fee = u64::try_from(
            u128::from(fee_rate.max(1))
                .saturating_mul(u128::from(tx_size))
                .div_ceil(1000),
        )
        .map_err(|_| anyhow!("funded commitment tx fee overflow"))?;
        let required_capacity = min_change_capacity
            .checked_add(fee)
            .ok_or_else(|| anyhow!("funded commitment tx required capacity overflow"))?;

        if fee_inputs_capacity >= required_capacity {
            let change_capacity = fee_inputs_capacity - fee;
            let unsigned = assemble_unsigned(&fee_inputs, change_capacity);
            let signed = sign_secp256k1_group_at_witness_index(unsigned, signer, 1);
            return Ok((signed, fee_inputs));
        }

        let deficit = required_capacity - fee_inputs_capacity;
        let mut query = CellQueryOptions::new(local_lock_script.clone(), PrimaryScriptType::Lock);
        query.script_search_mode = Some(SearchMode::Exact);
        query.secondary_script_len_range = Some(ValueRangeOption::new_exact(0));
        query.data_len_range = Some(ValueRangeOption::new_exact(0));
        query.min_total_capacity = deficit;

        let (cells, _) = cell_collector
            .collect_live_cells_async(&query, true)
            .await
            .map_err(|err| anyhow!("failed to collect fee cells for commitment tx: {err}"))?;

        let mut added_any = false;
        for cell in cells {
            if !seen_outpoints.insert(cell.out_point.clone()) {
                continue;
            }
            let cap: u64 = cell.output.capacity().unpack();
            let candidate = ExtraFeeInput {
                tx_hash: cell.out_point.tx_hash().into(),
                index: cell.out_point.index().unpack(),
                capacity: cap,
            };
            verify_extra_fee_input(&candidate, local_lock_script, tx_resolver).await?;
            fee_inputs_capacity = fee_inputs_capacity
                .checked_add(cap)
                .ok_or_else(|| anyhow!("commitment tx fee input capacity overflow"))?;
            fee_inputs.push(cell.out_point);
            added_any = true;
        }
        if !added_any {
            return Err(anyhow!(
                "insufficient local wallet capacity to fund commitment tx fee (have {}, need {})",
                fee_inputs_capacity,
                required_capacity
            ));
        }
    }

    Err(anyhow!(
        "exceeded max fee collection rounds for commitment tx"
    ))
}

/// Result of constructing a signed CPFP child transaction.
pub struct BuiltCpfpChild {
    pub tx: TransactionView,
    pub fee: u64,
    pub size: u64,
    pub extra_fee_inputs: Vec<ExtraFeeInput>,
    pub newly_picked_inputs: Vec<OutPoint>,
}

/// Build and sign a CPFP child transaction spending `target`'s bumpable output (plus any
/// reused or newly collected local wallet cells if needed to cover `child_fee` + min change).
#[allow(clippy::too_many_arguments)]
pub async fn build_cpfp_child_tx<C: CellCollector, R: ExtraInputTxResolver>(
    target: &BumpTarget,
    parent_fee: u64,
    min_replace_fee: Option<u64>,
    min_pool_fee_rate: u64,
    bump_percent: u64,
    max_fee_rate: u64,
    local_lock_script: &Script,
    secp_cell_deps: Vec<CellDep>,
    signer: &LocalSigner,
    cell_collector: &mut C,
    tx_resolver: &R,
    reusable_extra_inputs: &[ExtraFeeInput],
) -> Result<Option<BuiltCpfpChild>, anyhow::Error> {
    let change_output_template = CellOutput::new_builder()
        .lock(local_lock_script.clone())
        .build();
    let min_change_capacity = change_output_template
        .occupied_capacity(Capacity::shannons(0))
        .map_err(|err| anyhow!("failed to compute change occupied capacity: {err}"))?
        .as_u64();

    let placeholder_witness = WitnessArgs::new_builder()
        .lock(Some(Bytes::from(vec![0u8; 65])).pack())
        .build();

    let bump_out_point = OutPoint::new(target.parent_tx_hash.into(), target.bump_output_index);
    let mut extra_inputs: Vec<ExtraFeeInput> = reusable_extra_inputs.to_vec();
    let mut newly_picked_inputs: Vec<OutPoint> = Vec::new();
    let mut seen_outpoints: HashSet<OutPoint> = HashSet::from([bump_out_point.clone()]);
    let mut total_input_capacity = target.bump_output_capacity;
    for extra in &extra_inputs {
        let op = extra.out_point();
        if !seen_outpoints.insert(op) {
            return Err(anyhow!(
                "duplicate extra fee input {}:{} in CPFP replacement",
                extra.tx_hash,
                extra.index
            ));
        }
        verify_extra_fee_input(extra, local_lock_script, tx_resolver).await?;
        total_input_capacity = total_input_capacity
            .checked_add(extra.capacity)
            .ok_or_else(|| anyhow!("CPFP child input capacity overflow"))?;
    }

    let prev_child = target.current_child.as_ref().map(|c| (c.fee, c.size));

    let assemble_unsigned = |extras: &[ExtraFeeInput], out_cap: u64| -> TransactionView {
        let mut builder = Transaction::default()
            .as_advanced_builder()
            .cell_deps(secp_cell_deps.clone())
            .input(
                CellInput::new_builder()
                    .previous_output(bump_out_point.clone())
                    .build(),
            );
        for extra in extras {
            builder = builder.input(
                CellInput::new_builder()
                    .previous_output(extra.out_point())
                    .build(),
            );
        }
        builder
            .output(
                change_output_template
                    .clone()
                    .as_builder()
                    .capacity(out_cap)
                    .build(),
            )
            .output_data(Bytes::default().pack())
            .witness(placeholder_witness.as_bytes().pack())
            .build()
    };

    for _ in 0..=MAX_EXTRA_FEE_COLLECT_ROUNDS {
        let probe_tx = assemble_unsigned(&extra_inputs, min_change_capacity);
        let child_size = u64::try_from(probe_tx.data().serialized_size_in_block())
            .map_err(|_| anyhow!("CPFP child tx size does not fit into u64"))?;

        let Some(child_fee) = compute_next_child_fee(
            parent_fee,
            target.parent_size,
            child_size,
            prev_child,
            min_replace_fee,
            min_pool_fee_rate,
            bump_percent,
            max_fee_rate,
        ) else {
            return Ok(None);
        };

        let required_capacity = min_change_capacity
            .checked_add(child_fee)
            .ok_or_else(|| anyhow!("CPFP required capacity overflow"))?;

        if total_input_capacity >= required_capacity {
            let change_capacity = total_input_capacity - child_fee;
            let unsigned_tx = assemble_unsigned(&extra_inputs, change_capacity);
            let final_size = u64::try_from(unsigned_tx.data().serialized_size_in_block())
                .map_err(|_| anyhow!("CPFP child tx size does not fit into u64"))?;
            let signed_tx = sign_secp256k1_group_tx(unsigned_tx, signer);
            return Ok(Some(BuiltCpfpChild {
                tx: signed_tx,
                fee: child_fee,
                size: final_size,
                extra_fee_inputs: extra_inputs,
                newly_picked_inputs,
            }));
        }

        let deficit = required_capacity - total_input_capacity;
        let mut query = CellQueryOptions::new(local_lock_script.clone(), PrimaryScriptType::Lock);
        query.script_search_mode = Some(SearchMode::Exact);
        query.secondary_script_len_range = Some(ValueRangeOption::new_exact(0));
        query.data_len_range = Some(ValueRangeOption::new_exact(0));
        query.min_total_capacity = deficit;

        let (cells, _) = cell_collector
            .collect_live_cells_async(&query, true)
            .await
            .map_err(|err| anyhow!("failed to collect extra fee cells for CPFP: {err}"))?;

        let mut added_any = false;
        for cell in cells {
            if !seen_outpoints.insert(cell.out_point.clone()) {
                continue;
            }
            let cap: u64 = cell.output.capacity().unpack();
            let tx_hash: Hash256 = cell.out_point.tx_hash().into();
            let index: u32 = cell.out_point.index().unpack();
            let candidate = ExtraFeeInput {
                tx_hash,
                index,
                capacity: cap,
            };
            verify_extra_fee_input(&candidate, local_lock_script, tx_resolver).await?;
            total_input_capacity = total_input_capacity
                .checked_add(cap)
                .ok_or_else(|| anyhow!("CPFP child input capacity overflow"))?;
            newly_picked_inputs.push(cell.out_point);
            extra_inputs.push(candidate);
            added_any = true;
        }
        if !added_any {
            return Err(anyhow!(
                "insufficient local wallet capacity for CPFP child tx (have {}, need {})",
                total_input_capacity,
                required_capacity
            ));
        }
    }

    Err(anyhow!(
        "exceeded max extra fee collection rounds for CPFP child tx"
    ))
}

/// Messages handled by [`SweeperActor`].
#[derive(Debug, AsRefStr)]
pub enum SweeperMessage {
    /// Register a newly broadcast parent transaction for CPFP monitoring.
    /// Idempotent: duplicate registrations for the same `tx.hash()` are ignored.
    RegisterParentTx {
        tx: TransactionView,
        parent_fee: Option<u64>,
        tracked_input: Option<OutPoint>,
    },
    /// Periodic check to inspect all tracked parent transactions and bump stuck ones.
    SweepTick,
}

pub struct SweeperActor<S> {
    store: S,
}

impl<S: SweeperStore> SweeperActor<S> {
    pub fn new(store: S) -> Self {
        Self { store }
    }
}

pub struct SweeperState {
    config: CkbConfig,
    signer: LocalSigner,
    local_lock_script: Script,
    tick_running: Arc<AtomicBool>,
}

#[async_trait::async_trait]
impl<S> Actor for SweeperActor<S>
where
    S: SweeperStore + Send + Sync + Clone + 'static,
{
    type Msg = SweeperMessage;
    type State = SweeperState;
    type Arguments = CkbConfig;

    async fn pre_start(
        &self,
        _myself: ActorRef<Self::Msg>,
        config: Self::Arguments,
    ) -> Result<Self::State, ActorProcessingErr> {
        let secret_key = config.read_secret_key()?;
        let signer = LocalSigner::new(secret_key);
        let local_lock_script =
            get_script_by_contract(Contract::Secp256k1Lock, signer.pubkey_hash());

        // Re-hold any persisted extra fee inputs across node restarts so funding / watchtower
        // cannot pick them while the sweeper's child tx is still in the mempool.
        let now_ms = crate::now_timestamp_as_millis_u64();
        let _restored = restore_persisted_bump_targets(&self.store, now_ms);

        Ok(SweeperState {
            config,
            signer,
            local_lock_script,
            tick_running: Arc::new(AtomicBool::new(false)),
        })
    }

    async fn handle(
        &self,
        _myself: ActorRef<Self::Msg>,
        message: Self::Msg,
        state: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        let _handle_log_guard = crate::utils::actor::ActorHandleLogGuard::new(
            "SweeperActor",
            message.as_ref().to_string(),
            "fiber.ckb.sweeper_actor",
            ACTOR_HANDLE_WARN_THRESHOLD_MS,
        );

        match message {
            SweeperMessage::RegisterParentTx {
                tx,
                parent_fee,
                tracked_input,
            } => {
                if !state.config.sweeper_enabled {
                    return Ok(());
                }
                let parent_tx_hash: Hash256 = tx.hash().into();
                if self.store.has_bump_target_key(&parent_tx_hash) {
                    return Ok(());
                }
                let Some((bump_output_index, bump_output_capacity)) =
                    find_bumpable_output(&tx, &state.local_lock_script)
                else {
                    debug!(
                        %parent_tx_hash,
                        "No local pure-CKB output available for CPFP; skipping sweeper registration"
                    );
                    return Ok(());
                };
                let parent_size = u64::try_from(tx.data().serialized_size_in_block()).unwrap_or(0);
                if parent_size == 0 {
                    return Ok(());
                }
                let target = BumpTarget {
                    parent_tx_hash,
                    parent_size,
                    parent_fee,
                    bump_output_index,
                    bump_output_capacity,
                    tracked_input: tracked_input
                        .map(|op| (op.tx_hash().into(), op.index().unpack())),
                    registered_at_ms: crate::now_timestamp_as_millis_u64(),
                    bump_count: 0,
                    current_child: None,
                };
                debug!(
                    %parent_tx_hash,
                    bump_output_index,
                    bump_output_capacity,
                    parent_size,
                    ?parent_fee,
                    "Registered parent tx with CPFP sweeper"
                );
                self.store.insert_bump_target(target);
            }
            SweeperMessage::SweepTick => {
                if !state.config.sweeper_enabled {
                    return Ok(());
                }
                if state
                    .tick_running
                    .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                    .is_err()
                {
                    return Ok(());
                }
                let running = state.tick_running.clone();
                let store = self.store.clone();
                let config = state.config.clone();
                let signer = state.signer.clone();
                let local_lock_script = state.local_lock_script.clone();
                ractor::concurrency::spawn(async move {
                    run_sweep_tick(&store, &config, &signer, &local_lock_script).await;
                    running.store(false, Ordering::SeqCst);
                });
            }
        }
        Ok(())
    }
}

async fn run_sweep_tick<S: SweeperStore>(
    store: &S,
    config: &CkbConfig,
    signer: &LocalSigner,
    local_lock_script: &Script,
) {
    let targets = store.get_all_bump_targets();
    if targets.is_empty() {
        return;
    }

    let ckb_client = config.ckb_rpc_client();
    let min_pool_fee_rate = match ckb_client.tx_pool_info().await {
        Ok(info) => info.min_fee_rate.value().max(FALLBACK_MIN_FEE_RATE),
        Err(err) => {
            debug!("Sweeper failed to query tx_pool_info: {err:?}");
            FALLBACK_MIN_FEE_RATE
        }
    };

    let bump_interval_ms = config
        .sweeper_bump_interval_seconds
        .max(1)
        .saturating_mul(1000);
    let unknown_grace_ms = bump_interval_ms.max(60_000);

    let secp_cell_deps = match get_cell_deps(vec![Contract::Secp256k1Lock], &None).await {
        Ok(deps) => deps,
        Err(err) => {
            warn!("Sweeper failed to resolve Secp256k1Lock cell deps: {err:?}");
            return;
        }
    };

    let mut cell_collector = TakingCollector::new(
        new_default_cell_collector(&config.rpc_url),
        Taker::Sweeper,
        config.rpc_url.clone(),
    );

    for mut target in targets {
        let now_ms = crate::now_timestamp_as_millis_u64();
        let parent_res = match ckb_client
            .get_transaction(target.parent_tx_hash.into())
            .await
        {
            Ok(res) => res,
            Err(err) => {
                debug!(
                    parent_tx_hash = %target.parent_tx_hash,
                    "Sweeper failed to query parent tx status: {err:?}"
                );
                continue;
            }
        };

        let Some(parent_res) = parent_res else {
            if now_ms >= target.registered_at_ms.saturating_add(unknown_grace_ms) {
                debug!(
                    parent_tx_hash = %target.parent_tx_hash,
                    "Parent tx not found on CKB node after grace period; removing sweeper target"
                );
                cleanup_target(store, &target);
            }
            continue;
        };

        match parent_res.tx_status.status {
            Status::Committed => {
                info!(
                    parent_tx_hash = %target.parent_tx_hash,
                    bump_count = target.bump_count,
                    "Tracked parent tx committed; removing sweeper target"
                );
                cleanup_target(store, &target);
                continue;
            }
            Status::Rejected => {
                info!(
                    parent_tx_hash = %target.parent_tx_hash,
                    reason = ?parent_res.tx_status.reason,
                    "Tracked parent tx rejected; removing sweeper target"
                );
                cleanup_target(store, &target);
                continue;
            }
            Status::Unknown => {
                if now_ms >= target.registered_at_ms.saturating_add(unknown_grace_ms) {
                    debug!(
                        parent_tx_hash = %target.parent_tx_hash,
                        "Tracked parent tx unknown after grace period; removing sweeper target"
                    );
                    cleanup_target(store, &target);
                }
                continue;
            }
            Status::Pending | Status::Proposed => {}
        }

        // Backfill parent_fee from CKB RPC if not known at registration time.
        if target.parent_fee.is_none() {
            if let Some(fee) = parent_res.fee {
                target.parent_fee = Some(fee.value());
                store.insert_bump_target(target.clone());
            }
        }
        let Some(parent_fee) = target.parent_fee else {
            debug!(
                parent_tx_hash = %target.parent_tx_hash,
                "Parent tx fee not yet available from CKB RPC; waiting for next tick"
            );
            continue;
        };

        let last_attempt_ms = target
            .current_child
            .as_ref()
            .map(|c| c.sent_at_ms)
            .unwrap_or(target.registered_at_ms);
        if now_ms < last_attempt_ms.saturating_add(bump_interval_ms) {
            continue;
        }

        // Inspect existing CPFP child (if any) to get CKB's exact min_replace_fee.
        let mut min_replace_fee: Option<u64> = None;
        let mut reusable_extra_inputs: Vec<ExtraFeeInput> = Vec::new();
        if let Some(child) = target.current_child.clone() {
            match ckb_client.get_transaction(child.tx_hash.into()).await {
                Ok(Some(child_res)) => match child_res.tx_status.status {
                    Status::Committed => {
                        continue;
                    }
                    Status::Pending | Status::Proposed => {
                        min_replace_fee = child_res.min_replace_fee.map(|f| f.value());
                        reusable_extra_inputs = child.extra_fee_inputs;
                    }
                    Status::Rejected | Status::Unknown => {
                        // Previous child is gone from mempool; release old extra holds and build fresh.
                        held_cells::release_for_sweeper(
                            child.extra_fee_inputs.iter().map(ExtraFeeInput::out_point),
                        );
                        target.current_child = None;
                        store.insert_bump_target(target.clone());
                    }
                },
                Ok(None) => {
                    held_cells::release_for_sweeper(
                        child.extra_fee_inputs.iter().map(ExtraFeeInput::out_point),
                    );
                    target.current_child = None;
                    store.insert_bump_target(target.clone());
                }
                Err(err) => {
                    debug!(
                        child_tx_hash = %child.tx_hash,
                        "Sweeper failed to query previous child tx status: {err:?}"
                    );
                    continue;
                }
            }
        }

        let built = match build_cpfp_child_tx(
            &target,
            parent_fee,
            min_replace_fee,
            min_pool_fee_rate,
            config.sweeper_fee_bump_percent,
            config.sweeper_max_fee_rate,
            local_lock_script,
            secp_cell_deps.clone().into_iter().collect(),
            signer,
            &mut cell_collector,
            &ckb_client,
            &reusable_extra_inputs,
        )
        .await
        {
            Ok(Some(built)) => built,
            Ok(None) => {
                debug!(
                    parent_tx_hash = %target.parent_tx_hash,
                    bump_count = target.bump_count,
                    max_fee_rate = config.sweeper_max_fee_rate,
                    "Sweeper reached max_fee_rate cap; no further bump"
                );
                continue;
            }
            Err(err) => {
                warn!(
                    parent_tx_hash = %target.parent_tx_hash,
                    "Sweeper failed to build CPFP child tx: {err:#}"
                );
                continue;
            }
        };

        let child_tx_hash: Hash256 = built.tx.hash().into();
        match send_child_tx(&ckb_client, &built.tx).await {
            Ok(()) => {
                held_cells::hold_for_sweeper(
                    built.extra_fee_inputs.iter().map(ExtraFeeInput::out_point),
                    now_ms,
                );
                target.bump_count = target.bump_count.saturating_add(1);
                target.current_child = Some(ChildBumpState {
                    tx_hash: child_tx_hash,
                    fee: built.fee,
                    size: built.size,
                    extra_fee_inputs: built.extra_fee_inputs,
                    sent_at_ms: now_ms,
                });
                info!(
                    parent_tx_hash = %target.parent_tx_hash,
                    %child_tx_hash,
                    child_fee = built.fee,
                    child_size = built.size,
                    bump_count = target.bump_count,
                    "Broadcast CPFP child transaction"
                );
                store.insert_bump_target(target);
            }
            Err(err) => {
                held_cells::release_for_sweeper(built.newly_picked_inputs);
                warn!(
                    parent_tx_hash = %target.parent_tx_hash,
                    %child_tx_hash,
                    "Failed to broadcast CPFP child tx: {err:?}"
                );
            }
        }
    }
}

async fn send_child_tx(
    ckb_client: &CkbRpcAsyncClient,
    tx: &TransactionView,
) -> Result<(), RpcError> {
    match ckb_client.send_transaction(tx.data().into(), None).await {
        Ok(_) => Ok(()),
        Err(RpcError::Rpc(e)) if e.code.code() == -1107 => Ok(()),
        Err(err) => Err(err),
    }
}

fn cleanup_target<S: SweeperStore>(store: &S, target: &BumpTarget) {
    if let Some(child) = &target.current_child {
        held_cells::release_for_sweeper(
            child.extra_fee_inputs.iter().map(ExtraFeeInput::out_point),
        );
    }
    store.delete_bump_target(&target.parent_tx_hash);
}
