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
pub use fiber_types::{BumpTarget, ChildBumpState, ExtraFeeInput};
use parking_lot::Mutex;
use ractor::{Actor, ActorProcessingErr, ActorRef};
use strum::AsRefStr;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use super::{
    client::{with_ckb_rpc_timeout, with_ckb_rpc_timeout_raw},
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
/// Require this many on-chain confirmations before deleting a committed bump target
/// and releasing its sweeper holds, so a shallow reorg cannot orphan an unconfirmed tx.
const SWEEPER_CONFIRMATIONS: u64 = 4;

/// Persistence interface for [`SweeperActor`].
pub trait SweeperStore {
    /// Load the persisted [`BumpTarget`] for `parent_tx_hash`, if present.
    fn get_bump_target(&self, parent_tx_hash: &Hash256) -> Option<BumpTarget>;
    /// Insert or update a persisted [`BumpTarget`] keyed by its `parent_tx_hash`.
    fn insert_bump_target(&self, target: BumpTarget);
    /// Delete the persisted [`BumpTarget`] for `parent_tx_hash`, if present.
    fn delete_bump_target(&self, parent_tx_hash: &Hash256);
    /// Load all persisted [`BumpTarget`] records currently stored.
    fn get_all_bump_targets(&self) -> Vec<BumpTarget>;

    /// Return all active bump targets whose `tracked_input` matches `out_point`.
    fn find_bump_targets_by_tracked_input(&self, out_point: &OutPoint) -> Vec<BumpTarget> {
        let tx_hash: Hash256 = out_point.tx_hash().into();
        let index: u32 = out_point.index().unpack();
        self.get_all_bump_targets()
            .into_iter()
            .filter(|target| target.tracked_input == Some((tx_hash, index)))
            .collect()
    }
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

#[derive(Debug, PartialEq, Eq)]
enum ChildFeeDecision {
    Fee(u64),
    MaxFeeRateReached,
    RbfDisabled,
    Pinned {
        adjusted_min_replace_fee: u128,
        step_budget: u128,
    },
}

/// Resolve `(min_pool_fee_rate, min_rbf_rate)` from CKB `tx_pool_info`.
///
/// CKB enables RBF only when `min_rbf_rate > min_fee_rate`. When `tx_pool_info`
/// is unavailable (RPC error) or reports `min_rbf_rate <= min_fee_rate`, both
/// returned rates are equal so RBF replacements are safely skipped while initial
/// CPFP child transactions can still proceed.
fn resolve_pool_fee_rates(pool_rates: Option<(u64, u64)>) -> (u64, u64) {
    match pool_rates {
        Some((raw_min_fee_rate, raw_min_rbf_rate)) => {
            let min_pool_fee_rate = raw_min_fee_rate.max(FALLBACK_MIN_FEE_RATE);
            let min_rbf_rate = if raw_min_rbf_rate > raw_min_fee_rate {
                raw_min_rbf_rate.max(min_pool_fee_rate.saturating_add(1))
            } else {
                min_pool_fee_rate
            };
            (min_pool_fee_rate, min_rbf_rate)
        }
        None => (FALLBACK_MIN_FEE_RATE, FALLBACK_MIN_FEE_RATE),
    }
}

#[allow(clippy::too_many_arguments)]
fn compute_next_child_fee_decision(
    parent_fee: u64,
    parent_size: u64,
    child_size: u64,
    prev_child: Option<(u64, u64)>,
    min_replace_fee: Option<u64>,
    min_pool_fee_rate: u64,
    min_rbf_rate: u64,
    bump_percent: u64,
    max_fee_rate: u64,
) -> ChildFeeDecision {
    if parent_size == 0 || child_size == 0 || max_fee_rate == 0 {
        return ChildFeeDecision::MaxFeeRateReached;
    }

    // CKB only enables RBF when `min_rbf_rate > min_fee_rate`. Avoid broadcasting a
    // doomed RBF replacement when the node has RBF disabled.
    if prev_child.is_some() && min_rbf_rate <= min_pool_fee_rate {
        return ChildFeeDecision::RbfDisabled;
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
        return ChildFeeDecision::MaxFeeRateReached;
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
    if parent_fee_128 >= max_total_fee {
        return ChildFeeDecision::MaxFeeRateReached;
    }
    let max_child_fee = max_total_fee - parent_fee_128;

    let min_standalone_child_fee = u128::from(min_pool_fee_rate)
        .saturating_mul(child_size_128)
        .div_ceil(1000);
    if min_standalone_child_fee > max_child_fee {
        return ChildFeeDecision::MaxFeeRateReached;
    }

    let min_rbf_child_fee = u128::from(min_rbf_rate)
        .saturating_mul(child_size_128)
        .div_ceil(1000);

    // Always compute CKB's local RBF floor when replacing an existing child, so:
    // 1. `Status::Proposed` (where RPC returns `min_replace_fee: None`) still satisfies RBF.
    // 2. Size growth (S2 > S1, e.g. adding an extra fee input) still satisfies CKB's strict
    //    feerate increase (`new_fee * S1 > prev_fee * S2`) and `min_rbf_rate` incremental relay fee.
    let local_rbf_floor = match prev_child {
        Some((prev_fee, prev_size)) if prev_size > 0 => {
            let prev_fee_128 = u128::from(prev_fee);
            let prev_size_128 = u128::from(prev_size);
            let strict_feerate_floor = prev_fee_128
                .saturating_mul(child_size_128)
                .saturating_div(prev_size_128)
                .saturating_add(1);
            let incremental_relay_floor = prev_fee_128.saturating_add(min_rbf_child_fee);
            strict_feerate_floor.max(incremental_relay_floor)
        }
        Some((prev_fee, _)) => u128::from(prev_fee).saturating_add(min_rbf_child_fee),
        None => 0,
    };
    if local_rbf_floor > max_child_fee {
        return ChildFeeDecision::MaxFeeRateReached;
    }

    let target_child_fee = target_total_fee
        .saturating_sub(parent_fee_128)
        .max(min_standalone_child_fee);
    let base_needed = target_child_fee.max(local_rbf_floor);

    // Bound single-step RBF jumps to the current step's fee budget (+1 shannon rounding slack
    // for ceil(a) + ceil(b) vs ceil(a + b) when scaling RPC `min_replace_fee` from S1 to S2)
    // so an external `cell_dep` descendant cannot force a 1-step jump to `max_fee_rate`.
    let step_budget = if prev_child.is_some() {
        base_needed.saturating_add(1).min(max_child_fee)
    } else {
        base_needed.min(max_child_fee)
    };

    let needed_child_fee = if let Some(mrf) = min_replace_fee {
        let adjusted_mrf = match prev_child {
            Some((_, prev_size)) if prev_size > 0 && child_size > prev_size => {
                let size_delta = u128::from(child_size - prev_size);
                let extra_relay = u128::from(min_rbf_rate)
                    .saturating_mul(size_delta)
                    .div_ceil(1000);
                u128::from(mrf).saturating_add(extra_relay)
            }
            _ => u128::from(mrf),
        };
        if adjusted_mrf > step_budget {
            return ChildFeeDecision::Pinned {
                adjusted_min_replace_fee: adjusted_mrf,
                step_budget,
            };
        }
        base_needed.max(adjusted_mrf)
    } else {
        base_needed
    };

    if needed_child_fee == 0 {
        return ChildFeeDecision::MaxFeeRateReached;
    }

    match u64::try_from(needed_child_fee) {
        Ok(fee) => ChildFeeDecision::Fee(fee),
        Err(_) => ChildFeeDecision::MaxFeeRateReached,
    }
}

/// Compute the required fee (in shannons) for the next CPFP child transaction.
///
/// Returns `None` if the effective package fee rate has already reached `max_fee_rate`,
/// if RBF is disabled on the node (`min_rbf_rate <= min_pool_fee_rate`) for a replacement,
/// or if CKB's `min_replace_fee` exceeds the single-step fee budget (e.g. due to pinning)
/// or cannot be satisfied within `max_fee_rate`.
#[allow(clippy::too_many_arguments)]
pub fn compute_next_child_fee(
    parent_fee: u64,
    parent_size: u64,
    child_size: u64,
    prev_child: Option<(u64, u64)>,
    min_replace_fee: Option<u64>,
    min_pool_fee_rate: u64,
    min_rbf_rate: u64,
    bump_percent: u64,
    max_fee_rate: u64,
) -> Option<u64> {
    match compute_next_child_fee_decision(
        parent_fee,
        parent_size,
        child_size,
        prev_child,
        min_replace_fee,
        min_pool_fee_rate,
        min_rbf_rate,
        bump_percent,
        max_fee_rate,
    ) {
        ChildFeeDecision::Fee(fee) => Some(fee),
        ChildFeeDecision::MaxFeeRateReached
        | ChildFeeDecision::RbfDisabled
        | ChildFeeDecision::Pinned { .. } => None,
    }
}

/// Sign a CKB transaction whose inputs all belong to the same `secp256k1_blake160_sighash_all`
/// lock script group, placing the signature in `witness[0]`.
pub fn sign_secp256k1_group_tx(tx: TransactionView, signer: &LocalSigner) -> TransactionView {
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

    tx_data
        .as_advanced_builder()
        .set_witnesses(vec![signed_witness.as_bytes().pack()])
        .build()
}

/// Result of constructing a signed CPFP child transaction.
pub struct BuiltCpfpChild {
    /// Signed CPFP child transaction ready to broadcast.
    pub tx: TransactionView,
    /// Fee paid by this child transaction in shannons.
    pub fee: u64,
    /// Serialized size of this child transaction in bytes (`serialized_size_in_block`).
    pub size: u64,
    /// Extra local wallet cells spent alongside the parent's bumpable output.
    pub extra_fee_inputs: Vec<ExtraFeeInput>,
    /// Newly collected wallet cells held during construction (excluding reused inputs).
    pub newly_picked_inputs: Vec<OutPoint>,
}

/// Validate an extra CPFP input against the live cell returned by CKB RPC before signing.
/// Rejects spent/missing cells, foreign locks, typed/data-bearing cells, or capacity mismatches
/// so an inconsistent indexer cannot push the actual on-chain fee above the operator's ceiling.
fn verify_extra_fee_input_cell(
    expected: &ExtraFeeInput,
    local_lock_script: &Script,
    status: &str,
    output: Option<&CellOutput>,
    data: Option<&[u8]>,
) -> Result<u64, anyhow::Error> {
    if status != "live" {
        return Err(anyhow!(
            "extra CPFP input {}:{} is not live (status={status})",
            expected.tx_hash,
            expected.index
        ));
    }
    let output = output.ok_or_else(|| {
        anyhow!(
            "extra CPFP input {}:{} missing cell output from get_live_cell",
            expected.tx_hash,
            expected.index
        )
    })?;
    if output.lock() != *local_lock_script {
        return Err(anyhow!(
            "extra CPFP input {}:{} lock script does not match local lock",
            expected.tx_hash,
            expected.index
        ));
    }
    if output.type_().is_some() {
        return Err(anyhow!(
            "extra CPFP input {}:{} unexpectedly has a type script",
            expected.tx_hash,
            expected.index
        ));
    }
    let data = data.ok_or_else(|| {
        anyhow!(
            "extra CPFP input {}:{} missing cell data from get_live_cell",
            expected.tx_hash,
            expected.index
        )
    })?;
    if !data.is_empty() {
        return Err(anyhow!(
            "extra CPFP input {}:{} unexpectedly has non-empty data",
            expected.tx_hash,
            expected.index
        ));
    }
    let actual_capacity: u64 = output.capacity().unpack();
    if actual_capacity != expected.capacity {
        return Err(anyhow!(
            "extra CPFP input {}:{} capacity mismatch: expected {}, on-chain {}",
            expected.tx_hash,
            expected.index,
            expected.capacity,
            actual_capacity
        ));
    }
    Ok(actual_capacity)
}

async fn verify_extra_fee_inputs(
    ckb_client: &CkbRpcAsyncClient,
    extra_inputs: &[ExtraFeeInput],
    local_lock_script: &Script,
) -> Result<u64, anyhow::Error> {
    let mut verified_extra_capacity: u64 = 0;
    for extra in extra_inputs {
        let cell_with_status =
            with_ckb_rpc_timeout(ckb_client.get_live_cell(extra.out_point().into(), true))
                .await
                .map_err(|err| {
                    anyhow!(
                        "failed to verify extra CPFP input {}:{}: {err:?}",
                        extra.tx_hash,
                        extra.index
                    )
                })?;
        let output = cell_with_status
            .cell
            .as_ref()
            .map(|cell| CellOutput::from(cell.output.clone()));
        let data = cell_with_status
            .cell
            .as_ref()
            .and_then(|cell| cell.data.as_ref().map(|d| d.content.as_bytes()));
        let verified_cap = verify_extra_fee_input_cell(
            extra,
            local_lock_script,
            &cell_with_status.status,
            output.as_ref(),
            data,
        )?;
        verified_extra_capacity = verified_extra_capacity
            .checked_add(verified_cap)
            .ok_or_else(|| anyhow!("verified CPFP extra input capacity overflow"))?;
    }
    Ok(verified_extra_capacity)
}

/// Releases any newly picked sweeper fee cells on drop unless ownership is explicitly
/// transferred via [`Self::into_inner`], ensuring every error, `Ok(None)`, or cancellation
/// exit from [`build_cpfp_child_tx`] frees its temporary holds immediately.
struct NewlyPickedHoldGuard {
    owner: Hash256,
    out_points: Vec<OutPoint>,
}

impl NewlyPickedHoldGuard {
    fn new(owner: Hash256) -> Self {
        Self {
            owner,
            out_points: Vec::new(),
        }
    }

    fn push(&mut self, out_point: OutPoint) {
        self.out_points.push(out_point);
    }

    fn into_inner(mut self) -> Vec<OutPoint> {
        std::mem::take(&mut self.out_points)
    }
}

impl Drop for NewlyPickedHoldGuard {
    fn drop(&mut self) {
        if !self.out_points.is_empty() {
            held_cells::release_for_sweeper(self.owner, std::mem::take(&mut self.out_points));
        }
    }
}

/// Build and sign a CPFP child transaction spending `target`'s bumpable output (plus any
/// reused or newly collected local wallet cells if needed to cover `child_fee` + min change).
#[allow(clippy::too_many_arguments)]
pub async fn build_cpfp_child_tx<C: CellCollector>(
    target: &BumpTarget,
    parent_fee: u64,
    min_replace_fee: Option<u64>,
    min_pool_fee_rate: u64,
    min_rbf_rate: u64,
    bump_percent: u64,
    max_fee_rate: u64,
    local_lock_script: &Script,
    secp_cell_deps: Vec<CellDep>,
    signer: &LocalSigner,
    cell_collector: &mut C,
    reusable_extra_inputs: &[ExtraFeeInput],
    ckb_client: Option<&CkbRpcAsyncClient>,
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
    let mut newly_picked_inputs = NewlyPickedHoldGuard::new(target.parent_tx_hash);
    let mut seen_outpoints: HashSet<OutPoint> = HashSet::from([bump_out_point.clone()]);
    let mut total_input_capacity = target.bump_output_capacity;
    for extra in &extra_inputs {
        let op = extra.out_point();
        seen_outpoints.insert(op);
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

        let child_fee = match compute_next_child_fee_decision(
            parent_fee,
            target.parent_size,
            child_size,
            prev_child,
            min_replace_fee,
            min_pool_fee_rate,
            min_rbf_rate,
            bump_percent,
            max_fee_rate,
        ) {
            ChildFeeDecision::Fee(fee) => fee,
            ChildFeeDecision::MaxFeeRateReached => return Ok(None),
            ChildFeeDecision::RbfDisabled => {
                debug!(
                    parent_tx_hash = %target.parent_tx_hash,
                    min_pool_fee_rate,
                    min_rbf_rate,
                    "Skipping CPFP RBF bump: CKB node has RBF disabled (min_rbf_rate <= min_fee_rate)"
                );
                return Ok(None);
            }
            ChildFeeDecision::Pinned {
                adjusted_min_replace_fee,
                step_budget,
            } => {
                warn!(
                    parent_tx_hash = %target.parent_tx_hash,
                    adjusted_min_replace_fee,
                    step_budget,
                    "Skipping CPFP RBF bump: CKB min_replace_fee exceeds single-step fee budget (possible cell_dep pinning)"
                );
                return Ok(None);
            }
        };

        let required_capacity = min_change_capacity
            .checked_add(child_fee)
            .ok_or_else(|| anyhow!("CPFP required capacity overflow"))?;

        if total_input_capacity >= required_capacity {
            let change_capacity = total_input_capacity - child_fee;
            let unsigned_tx = assemble_unsigned(&extra_inputs, change_capacity);
            let final_size = u64::try_from(unsigned_tx.data().serialized_size_in_block())
                .map_err(|_| anyhow!("CPFP child tx size does not fit into u64"))?;
            let max_pkg_fee = u128::from(max_fee_rate)
                .saturating_mul(
                    u128::from(target.parent_size).saturating_add(u128::from(final_size)),
                )
                .div_ceil(1000);
            if u128::from(parent_fee).saturating_add(u128::from(child_fee)) > max_pkg_fee {
                return Ok(None);
            }
            if !extra_inputs.is_empty() {
                if let Some(client) = ckb_client {
                    let verified_extra_cap =
                        verify_extra_fee_inputs(client, &extra_inputs, local_lock_script).await?;
                    let verified_total_cap = target
                        .bump_output_capacity
                        .checked_add(verified_extra_cap)
                        .ok_or_else(|| anyhow!("verified CPFP input capacity overflow"))?;
                    if verified_total_cap.checked_sub(change_capacity) != Some(child_fee) {
                        return Err(anyhow!(
                            "verified CPFP fee accounting mismatch: inputs {} - change {} != {}",
                            verified_total_cap,
                            change_capacity,
                            child_fee
                        ));
                    }
                }
            }
            let signed_tx = sign_secp256k1_group_tx(unsigned_tx, signer);
            return Ok(Some(BuiltCpfpChild {
                tx: signed_tx,
                fee: child_fee,
                size: final_size,
                extra_fee_inputs: extra_inputs,
                newly_picked_inputs: newly_picked_inputs.into_inner(),
            }));
        }

        let deficit = required_capacity - total_input_capacity;
        let mut query = CellQueryOptions::new(local_lock_script.clone(), PrimaryScriptType::Lock);
        query.script_search_mode = Some(SearchMode::Exact);
        query.secondary_script_len_range = Some(ValueRangeOption::new_exact(0));
        query.data_len_range = Some(ValueRangeOption::new_exact(0));
        query.min_total_capacity = deficit;

        let (cells, _) =
            with_ckb_rpc_timeout(cell_collector.collect_live_cells_async(&query, true))
                .await
                .map_err(|err| anyhow!("failed to collect extra fee cells for CPFP: {err}"))?;

        let mut new_cells = Vec::with_capacity(cells.len());
        for cell in cells {
            if !seen_outpoints.insert(cell.out_point.clone()) {
                continue;
            }
            newly_picked_inputs.push(cell.out_point.clone());
            new_cells.push(cell);
        }
        let mut added_any = false;
        for cell in new_cells {
            let cap: u64 = cell.output.capacity().unpack();
            let tx_hash: Hash256 = cell.out_point.tx_hash().into();
            let index: u32 = cell.out_point.index().unpack();
            total_input_capacity = total_input_capacity
                .checked_add(cap)
                .ok_or_else(|| anyhow!("CPFP child input capacity overflow"))?;
            extra_inputs.push(ExtraFeeInput {
                tx_hash,
                index,
                capacity: cap,
            });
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
        /// Broadcast parent transaction to monitor for CPFP fee bumping.
        tx: TransactionView,
        /// Known parent transaction fee in shannons, or `None` to backfill from CKB RPC.
        parent_fee: Option<u64>,
        /// Optional watched parent input outpoint (e.g. commitment cell outpoint for watchtower txs).
        tracked_input: Option<OutPoint>,
        /// True if this parent transaction is a watchtower revocation (penalty) transaction.
        is_revocation: bool,
    },
    /// Persistently suppress CPFP fee bumping for any non-revocation bump targets tracking
    /// `out_point` (e.g. an obsolete settlement being superseded by a watchtower revocation).
    ///
    /// Suppressed targets remain persisted in the store (with their holds intact) so the
    /// watchtower can still compute revocation RBF conflict fees across retries and restarts,
    /// while the sweeper stops broadcasting new CPFP children for them and continues monitoring
    /// them for mempool eviction or on-chain confirmation cleanup.
    SuppressTrackedInput(OutPoint),
    /// Delete any suppressed non-revocation bump targets tracking `out_point` from the store
    /// and then release their scoped sweeper holds (called once the superseding revocation is
    /// confirmed accepted or the conflicting settlement is confirmed absent from the mempool).
    RemoveSuppressedTrackedInput(OutPoint),
    /// Periodic check to inspect all tracked parent transactions and bump stuck ones.
    SweepTick,
}

/// RAII guard that resets `tick_running` to `false` on drop, ensuring a panic or
/// task cancellation inside `run_sweep_tick` never permanently wedges future ticks.
struct SweepTickGuard(Arc<AtomicBool>);

impl Drop for SweepTickGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// Actor that tracks unconfirmed CKB parent transactions and performs periodic CPFP + child-RBF
/// fee bumping using local wallet outputs.
pub struct SweeperActor<S> {
    store: S,
}

impl<S: SweeperStore> SweeperActor<S> {
    /// Create a new [`SweeperActor`] backed by `store`.
    pub fn new(store: S) -> Self {
        Self { store }
    }
}

/// Runtime state owned by [`SweeperActor`].
pub struct SweeperState {
    config: CkbConfig,
    signer: LocalSigner,
    local_lock_script: Script,
    tick_running: Arc<AtomicBool>,
    store_lock: Arc<Mutex<()>>,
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
        let persisted = self.store.get_all_bump_targets();
        if !persisted.is_empty() {
            info!(
                count = persisted.len(),
                "Restored persisted CPFP sweeper targets"
            );
            for target in &persisted {
                refresh_target_holds(target, now_ms);
            }
        }

        Ok(SweeperState {
            config,
            signer,
            local_lock_script,
            tick_running: Arc::new(AtomicBool::new(false)),
            store_lock: Arc::new(Mutex::new(())),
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
                is_revocation,
            } => {
                if !state.config.sweeper_enabled {
                    return Ok(());
                }
                let parent_tx_hash: Hash256 = tx.hash().into();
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
                    is_revocation,
                    suppressed: false,
                    registered_at_ms: crate::now_timestamp_as_millis_u64(),
                    bump_count: 0,
                    current_child: None,
                    pending_child: None,
                    unknown_since_ms: None,
                };
                let inserted = {
                    let _guard = state.store_lock.lock();
                    if self.store.get_bump_target(&parent_tx_hash).is_some() {
                        false
                    } else {
                        self.store.insert_bump_target(target);
                        true
                    }
                };
                if inserted {
                    debug!(
                        %parent_tx_hash,
                        bump_output_index,
                        bump_output_capacity,
                        parent_size,
                        ?parent_fee,
                        "Registered parent tx with CPFP sweeper"
                    );
                }
            }
            SweeperMessage::SuppressTrackedInput(out_point) => {
                suppress_non_revocation_targets(&self.store, &state.store_lock, &out_point);
            }
            SweeperMessage::RemoveSuppressedTrackedInput(out_point) => {
                remove_suppressed_non_revocation_targets(
                    &self.store,
                    &state.store_lock,
                    &out_point,
                );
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
                let tick_guard = SweepTickGuard(state.tick_running.clone());
                let store = self.store.clone();
                let store_lock = state.store_lock.clone();
                let config = state.config.clone();
                let signer = state.signer.clone();
                let local_lock_script = state.local_lock_script.clone();
                let cancel = crate::tasks::new_tokio_cancellation_token();
                crate::tasks::spawn(async move {
                    let _tick_guard = tick_guard;
                    run_sweep_tick(
                        &store,
                        &store_lock,
                        &config,
                        &signer,
                        &local_lock_script,
                        &cancel,
                    )
                    .await;
                });
            }
        }
        Ok(())
    }
}

fn sort_bump_targets(targets: &mut [BumpTarget]) {
    // Prioritize revocation (penalty) targets ahead of settlements/funding so
    // limited local wallet cells and RPC budget serve time-critical revocations first.
    targets.sort_by(|a, b| {
        b.is_revocation
            .cmp(&a.is_revocation)
            .then_with(|| a.registered_at_ms.cmp(&b.registered_at_ms))
            .then_with(|| a.parent_tx_hash.cmp(&b.parent_tx_hash))
    });
}

fn refresh_target_holds(target: &BumpTarget, now_ms: u64) {
    let mut outpoints = Vec::new();
    if let Some(child) = &target.current_child {
        outpoints.extend(child.extra_fee_inputs.iter().map(ExtraFeeInput::out_point));
    }
    if let Some(pending) = &target.pending_child {
        outpoints.extend(
            pending
                .extra_fee_inputs
                .iter()
                .map(ExtraFeeInput::out_point),
        );
    }
    if !outpoints.is_empty() {
        held_cells::hold_for_sweeper(target.parent_tx_hash, outpoints, now_ms);
    }
}

fn refresh_target_holds_if_tracked<S: SweeperStore>(
    store: &S,
    store_lock: &Mutex<()>,
    target: &mut BumpTarget,
    now_ms: u64,
) -> bool {
    let _guard = store_lock.lock();
    let Some(stored) = store.get_bump_target(&target.parent_tx_hash) else {
        held_cells::release_all_for_sweeper(target.parent_tx_hash);
        return false;
    };
    target.suppressed |= stored.suppressed;
    refresh_target_holds(target, now_ms);
    true
}

fn suppress_non_revocation_targets<S: SweeperStore>(
    store: &S,
    store_lock: &Mutex<()>,
    out_point: &OutPoint,
) -> usize {
    let _guard = store_lock.lock();
    let matching = store.find_bump_targets_by_tracked_input(out_point);
    let mut suppressed = 0;
    for mut target in matching {
        if !target.is_revocation {
            if !target.suppressed {
                info!(
                    parent_tx_hash = %target.parent_tx_hash,
                    tracked_input = %out_point,
                    "Suppressing CPFP bumping for non-revocation sweeper target"
                );
                target.suppressed = true;
                store.insert_bump_target(target);
            }
            suppressed += 1;
        }
    }
    suppressed
}

fn remove_suppressed_non_revocation_targets<S: SweeperStore>(
    store: &S,
    store_lock: &Mutex<()>,
    out_point: &OutPoint,
) -> usize {
    let _guard = store_lock.lock();
    let matching = store.find_bump_targets_by_tracked_input(out_point);
    let mut removed = 0;
    for target in matching {
        if target.suppressed && !target.is_revocation {
            info!(
                parent_tx_hash = %target.parent_tx_hash,
                tracked_input = %out_point,
                "Removing suppressed non-revocation sweeper target for tracked input"
            );
            cleanup_target_locked(store, &target);
            removed += 1;
        }
    }
    removed
}

fn exclusive_outpoints(
    to_release: &[ExtraFeeInput],
    still_needed: Option<&[ExtraFeeInput]>,
) -> Vec<OutPoint> {
    let keep: HashSet<OutPoint> = still_needed
        .into_iter()
        .flatten()
        .map(ExtraFeeInput::out_point)
        .collect();
    to_release
        .iter()
        .map(ExtraFeeInput::out_point)
        .filter(|op| !keep.contains(op))
        .collect()
}

#[derive(Debug, PartialEq, Eq)]
enum PendingChildResolution {
    /// `pending_child` was accepted on-chain / in mempool and promoted to `current_child`.
    Promote { release_inputs: Vec<OutPoint> },
    /// `pending_child` was confirmed absent/rejected and cleared while keeping `current_child`.
    Discard { release_inputs: Vec<OutPoint> },
    /// Status check was ambiguous (RPC error); keep both slots for next tick recovery.
    Wait,
}

fn reconcile_pending_child(
    target: &mut BumpTarget,
    status: Result<Option<Status>, ()>,
) -> PendingChildResolution {
    let Some(pending) = target.pending_child.as_ref() else {
        return PendingChildResolution::Wait;
    };
    if should_rollback_failed_child_broadcast(status.clone()) {
        let current_inputs = target
            .current_child
            .as_ref()
            .map(|c| c.extra_fee_inputs.as_slice());
        let release_inputs = exclusive_outpoints(&pending.extra_fee_inputs, current_inputs);
        target.pending_child = None;
        PendingChildResolution::Discard { release_inputs }
    } else if matches!(
        status,
        Ok(Some(Status::Pending | Status::Proposed | Status::Committed))
    ) {
        let promoted = target.pending_child.take().expect("checked Some above");
        let release_inputs = target
            .current_child
            .as_ref()
            .map(|old| exclusive_outpoints(&old.extra_fee_inputs, Some(&promoted.extra_fee_inputs)))
            .unwrap_or_default();
        target.current_child = Some(promoted);
        target.bump_count = target.bump_count.saturating_add(1);
        PendingChildResolution::Promote { release_inputs }
    } else {
        PendingChildResolution::Wait
    }
}

#[derive(Debug, PartialEq, Eq)]
enum UnknownParentAction {
    /// First time seeing `Unknown` / `None`; `unknown_since_ms` was set to `Some(now_ms)`.
    RecordFirstUnknown,
    /// Still inside `unknown_grace_ms` since `unknown_since_ms`.
    WaitWithinGrace,
    /// `unknown_grace_ms` has elapsed since `unknown_since_ms`; safe to remove target.
    Cleanup,
}

fn handle_unknown_parent_status(
    target: &mut BumpTarget,
    now_ms: u64,
    unknown_grace_ms: u64,
) -> UnknownParentAction {
    if let Some(since_ms) = target.unknown_since_ms {
        if now_ms >= since_ms.saturating_add(unknown_grace_ms) {
            UnknownParentAction::Cleanup
        } else {
            UnknownParentAction::WaitWithinGrace
        }
    } else {
        target.unknown_since_ms = Some(now_ms);
        UnknownParentAction::RecordFirstUnknown
    }
}

fn has_sufficient_confirmations(
    commit_block_number: Option<u64>,
    tip_block_number: Option<u64>,
    required_confirmations: u64,
) -> bool {
    let (Some(commit), Some(tip)) = (commit_block_number, tip_block_number) else {
        return false;
    };
    tip.checked_sub(commit)
        .is_some_and(|depth| depth.saturating_add(1) >= required_confirmations)
}

fn persist_and_release_if_still_tracked<S: SweeperStore>(
    store: &S,
    store_lock: &Mutex<()>,
    target: &mut BumpTarget,
    release_inputs: Vec<OutPoint>,
) -> bool {
    let _guard = store_lock.lock();
    let Some(stored) = store.get_bump_target(&target.parent_tx_hash) else {
        held_cells::release_all_for_sweeper(target.parent_tx_hash);
        return false;
    };
    // Preserve `suppressed: true` if `SuppressTrackedInput` ran concurrently while this tick
    // was awaiting RPCs.
    target.suppressed |= stored.suppressed;
    store.insert_bump_target(target.clone());
    if !release_inputs.is_empty() {
        held_cells::release_for_sweeper(target.parent_tx_hash, release_inputs);
    }
    true
}

fn persist_if_still_tracked<S: SweeperStore>(
    store: &S,
    store_lock: &Mutex<()>,
    target: &mut BumpTarget,
) -> bool {
    persist_and_release_if_still_tracked(store, store_lock, target, Vec::new())
}

fn is_target_eligible_for_bump<S: SweeperStore>(
    store: &S,
    store_lock: &Mutex<()>,
    target: &mut BumpTarget,
) -> bool {
    let _guard = store_lock.lock();
    let Some(stored) = store.get_bump_target(&target.parent_tx_hash) else {
        held_cells::release_all_for_sweeper(target.parent_tx_hash);
        return false;
    };
    target.suppressed |= stored.suppressed;
    !target.suppressed
}

fn stage_pending_child_if_eligible<S: SweeperStore>(
    store: &S,
    store_lock: &Mutex<()>,
    target: &mut BumpTarget,
    pending_child: ChildBumpState,
    newly_picked_inputs: Vec<OutPoint>,
    now_ms: u64,
) -> bool {
    let _guard = store_lock.lock();
    let Some(stored) = store.get_bump_target(&target.parent_tx_hash) else {
        held_cells::release_for_sweeper(target.parent_tx_hash, newly_picked_inputs);
        held_cells::release_all_for_sweeper(target.parent_tx_hash);
        return false;
    };
    target.suppressed |= stored.suppressed;
    if target.suppressed {
        held_cells::release_for_sweeper(target.parent_tx_hash, newly_picked_inputs);
        return false;
    }
    held_cells::hold_for_sweeper(
        target.parent_tx_hash,
        pending_child
            .extra_fee_inputs
            .iter()
            .map(ExtraFeeInput::out_point),
        now_ms,
    );
    target.pending_child = Some(pending_child);
    store.insert_bump_target(target.clone());
    true
}

#[derive(Debug, PartialEq, Eq)]
enum SweepAwait<T> {
    Completed(T),
    Cancelled,
}

async fn await_or_cancel<F, T>(cancel: &CancellationToken, fut: F) -> SweepAwait<T>
where
    F: std::future::Future<Output = T>,
{
    tokio::select! {
        biased;
        _ = cancel.cancelled() => SweepAwait::Cancelled,
        res = fut => SweepAwait::Completed(res),
    }
}

async fn await_rpc_or_cancel<F, T, E>(
    cancel: &CancellationToken,
    fut: F,
) -> SweepAwait<Result<T, anyhow::Error>>
where
    F: std::future::Future<Output = Result<T, E>>,
    E: Into<anyhow::Error>,
{
    await_or_cancel(cancel, with_ckb_rpc_timeout(fut)).await
}

async fn run_sweep_tick<S: SweeperStore>(
    store: &S,
    store_lock: &Mutex<()>,
    config: &CkbConfig,
    signer: &LocalSigner,
    local_lock_script: &Script,
    cancel: &CancellationToken,
) {
    if cancel.is_cancelled() {
        return;
    }
    let mut targets = {
        let _guard = store_lock.lock();
        store.get_all_bump_targets()
    };
    if targets.is_empty() {
        return;
    }
    sort_bump_targets(&mut targets);

    let ckb_client = config.ckb_rpc_client();
    let SweepAwait::Completed(pool_info_res) =
        await_rpc_or_cancel(cancel, ckb_client.tx_pool_info()).await
    else {
        return;
    };
    let (min_pool_fee_rate, min_rbf_rate) = match pool_info_res {
        Ok(info) => {
            resolve_pool_fee_rates(Some((info.min_fee_rate.value(), info.min_rbf_rate.value())))
        }
        Err(err) => {
            debug!("Sweeper failed to query tx_pool_info: {err:?}");
            resolve_pool_fee_rates(None)
        }
    };

    let bump_interval_ms = config
        .sweeper_bump_interval_seconds
        .max(1)
        .saturating_mul(1000);
    let unknown_grace_ms = bump_interval_ms.max(60_000);

    let SweepAwait::Completed(secp_deps_res) =
        await_rpc_or_cancel(cancel, get_cell_deps(vec![Contract::Secp256k1Lock], &None)).await
    else {
        return;
    };
    let secp_cell_deps = match secp_deps_res {
        Ok(deps) => deps,
        Err(err) => {
            warn!("Sweeper failed to resolve Secp256k1Lock cell deps: {err:?}");
            return;
        }
    };

    let mut cached_tip_block_number: Option<Option<u64>> = None;

    for mut target in targets {
        if cancel.is_cancelled() {
            return;
        }
        let now_ms = crate::now_timestamp_as_millis_u64();

        // Verify the target was not concurrently removed (e.g. via RemoveSuppressedTrackedInput
        // while awaiting RPCs for an earlier target) before refreshing its active sweeper holds.
        if !refresh_target_holds_if_tracked(store, store_lock, &mut target, now_ms) {
            continue;
        }

        let SweepAwait::Completed(parent_res) = await_rpc_or_cancel(
            cancel,
            ckb_client.get_transaction(target.parent_tx_hash.into()),
        )
        .await
        else {
            return;
        };
        let parent_res = match parent_res {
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
            match handle_unknown_parent_status(&mut target, now_ms, unknown_grace_ms) {
                UnknownParentAction::RecordFirstUnknown => {
                    persist_if_still_tracked(store, store_lock, &mut target);
                }
                UnknownParentAction::WaitWithinGrace => {}
                UnknownParentAction::Cleanup => {
                    debug!(
                        parent_tx_hash = %target.parent_tx_hash,
                        "Parent tx not found on CKB node after grace period; removing sweeper target"
                    );
                    cleanup_target(store, store_lock, &target);
                }
            }
            continue;
        };

        match parent_res.tx_status.status {
            Status::Committed => {
                if target.unknown_since_ms.take().is_some()
                    && !persist_if_still_tracked(store, store_lock, &mut target)
                {
                    continue;
                }
                let commit_block_number = match parent_res.tx_status.block_number {
                    Some(num) => Some(num.value()),
                    None => match parent_res.tx_status.block_hash {
                        Some(block_hash) => {
                            let SweepAwait::Completed(header_res) =
                                await_rpc_or_cancel(cancel, ckb_client.get_header(block_hash))
                                    .await
                            else {
                                return;
                            };
                            match header_res {
                                Ok(Some(header)) => Some(header.inner.number.value()),
                                Ok(None) | Err(_) => None,
                            }
                        }
                        None => None,
                    },
                };
                let tip_block_number = match cached_tip_block_number {
                    Some(tip) => tip,
                    None => {
                        let SweepAwait::Completed(tip_res) =
                            await_rpc_or_cancel(cancel, ckb_client.get_tip_block_number()).await
                        else {
                            return;
                        };
                        let tip = tip_res.ok().map(|n| n.value());
                        cached_tip_block_number = Some(tip);
                        tip
                    }
                };
                if has_sufficient_confirmations(
                    commit_block_number,
                    tip_block_number,
                    SWEEPER_CONFIRMATIONS,
                ) {
                    info!(
                        parent_tx_hash = %target.parent_tx_hash,
                        bump_count = target.bump_count,
                        ?commit_block_number,
                        ?tip_block_number,
                        "Tracked parent tx confirmed; removing sweeper target"
                    );
                    cleanup_target(store, store_lock, &target);
                } else {
                    debug!(
                        parent_tx_hash = %target.parent_tx_hash,
                        ?commit_block_number,
                        ?tip_block_number,
                        required_confirmations = SWEEPER_CONFIRMATIONS,
                        "Tracked parent tx committed but awaiting confirmation depth"
                    );
                }
                continue;
            }
            Status::Rejected => {
                info!(
                    parent_tx_hash = %target.parent_tx_hash,
                    reason = ?parent_res.tx_status.reason,
                    "Tracked parent tx rejected; removing sweeper target"
                );
                cleanup_target(store, store_lock, &target);
                continue;
            }
            Status::Unknown => {
                match handle_unknown_parent_status(&mut target, now_ms, unknown_grace_ms) {
                    UnknownParentAction::RecordFirstUnknown => {
                        persist_if_still_tracked(store, store_lock, &mut target);
                    }
                    UnknownParentAction::WaitWithinGrace => {}
                    UnknownParentAction::Cleanup => {
                        debug!(
                            parent_tx_hash = %target.parent_tx_hash,
                            "Tracked parent tx unknown after grace period; removing sweeper target"
                        );
                        cleanup_target(store, store_lock, &target);
                    }
                }
                continue;
            }
            Status::Pending | Status::Proposed => {
                if target.unknown_since_ms.take().is_some()
                    && !persist_if_still_tracked(store, store_lock, &mut target)
                {
                    continue;
                }
            }
        }

        // Reconcile any in-flight `pending_child` left behind by an ambiguous broadcast or
        // crash before inspecting `current_child` or building another replacement.
        if let Some(pending) = target.pending_child.clone() {
            let SweepAwait::Completed(pending_res) =
                await_rpc_or_cancel(cancel, ckb_client.get_transaction(pending.tx_hash.into()))
                    .await
            else {
                return;
            };
            let pending_status = pending_res
                .map(|opt| opt.map(|res| res.tx_status.status))
                .map_err(|_| ());
            match reconcile_pending_child(&mut target, pending_status) {
                PendingChildResolution::Promote { release_inputs }
                | PendingChildResolution::Discard { release_inputs } => {
                    if !persist_and_release_if_still_tracked(
                        store,
                        store_lock,
                        &mut target,
                        release_inputs,
                    ) {
                        continue;
                    }
                }
                PendingChildResolution::Wait => {
                    debug!(
                        parent_tx_hash = %target.parent_tx_hash,
                        pending_child_tx_hash = %pending.tx_hash,
                        "Sweeper failed to query pending child tx status; waiting for next tick"
                    );
                    continue;
                }
            }
        }

        // Backfill parent_fee from CKB RPC if not known at registration time.
        if target.parent_fee.is_none() {
            if let Some(fee) = parent_res.fee {
                target.parent_fee = Some(fee.value());
                if !persist_if_still_tracked(store, store_lock, &mut target) {
                    continue;
                }
            }
        }
        let Some(parent_fee) = target.parent_fee else {
            debug!(
                parent_tx_hash = %target.parent_tx_hash,
                "Parent tx fee not yet available from CKB RPC; waiting for next tick"
            );
            continue;
        };

        // Stop here if this target was suppressed (e.g. an obsolete settlement superseded by
        // a watchtower revocation) or removed: keep it persisted for revocation RBF lookup
        // and lifecycle cleanup, but never build or broadcast new CPFP child txs for it.
        if !is_target_eligible_for_bump(store, store_lock, &mut target) {
            debug!(
                parent_tx_hash = %target.parent_tx_hash,
                suppressed = target.suppressed,
                "Sweeper target is suppressed or removed; skipping CPFP bump"
            );
            continue;
        }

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
            let SweepAwait::Completed(child_tx_res) =
                await_rpc_or_cancel(cancel, ckb_client.get_transaction(child.tx_hash.into())).await
            else {
                return;
            };
            match child_tx_res {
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
                        let release_inputs = child
                            .extra_fee_inputs
                            .iter()
                            .map(ExtraFeeInput::out_point)
                            .collect();
                        target.current_child = None;
                        if !persist_and_release_if_still_tracked(
                            store,
                            store_lock,
                            &mut target,
                            release_inputs,
                        ) {
                            continue;
                        }
                    }
                },
                Ok(None) => {
                    let release_inputs = child
                        .extra_fee_inputs
                        .iter()
                        .map(ExtraFeeInput::out_point)
                        .collect();
                    target.current_child = None;
                    if !persist_and_release_if_still_tracked(
                        store,
                        store_lock,
                        &mut target,
                        release_inputs,
                    ) {
                        continue;
                    }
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

        if !is_target_eligible_for_bump(store, store_lock, &mut target) {
            continue;
        }

        if target.current_child.is_some() && min_rbf_rate <= min_pool_fee_rate {
            debug!(
                parent_tx_hash = %target.parent_tx_hash,
                min_pool_fee_rate,
                min_rbf_rate,
                "Sweeper skipped CPFP RBF bump: CKB node has RBF disabled (min_rbf_rate <= min_fee_rate)"
            );
            continue;
        }

        let mut base_collector = new_default_cell_collector(&config.rpc_url);
        if let Err(err) = held_cells::lock_held(&mut base_collector, now_ms) {
            debug!(
                parent_tx_hash = %target.parent_tx_hash,
                "Sweeper failed to pre-lock held cells in collector: {err:?}"
            );
        }
        let mut cell_collector = TakingCollector::new(
            base_collector,
            Taker::Sweeper(target.parent_tx_hash),
            config.rpc_url.clone(),
        );

        let SweepAwait::Completed(built_res) = await_or_cancel(
            cancel,
            build_cpfp_child_tx(
                &target,
                parent_fee,
                min_replace_fee,
                min_pool_fee_rate,
                min_rbf_rate,
                config.sweeper_fee_bump_percent,
                config.sweeper_max_fee_rate,
                local_lock_script,
                secp_cell_deps.clone().into_iter().collect(),
                signer,
                &mut cell_collector,
                &reusable_extra_inputs,
                Some(&ckb_client),
            ),
        )
        .await
        else {
            return;
        };

        let built = match built_res {
            Ok(Some(built)) => built,
            Ok(None) => {
                debug!(
                    parent_tx_hash = %target.parent_tx_hash,
                    bump_count = target.bump_count,
                    max_fee_rate = config.sweeper_max_fee_rate,
                    "Sweeper skipped CPFP bump (max_fee_rate reached, RBF disabled, or pinned)"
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
        let pending_child = ChildBumpState {
            tx_hash: child_tx_hash,
            fee: built.fee,
            size: built.size,
            extra_fee_inputs: built.extra_fee_inputs,
            sent_at_ms: now_ms,
        };

        // Atomically verify the target was neither deleted nor suppressed while awaiting RPCs,
        // hold the candidate child's extra inputs, and persist `pending_child` BEFORE broadcast.
        if !stage_pending_child_if_eligible(
            store,
            store_lock,
            &mut target,
            pending_child,
            built.newly_picked_inputs,
            now_ms,
        ) {
            continue;
        }

        let SweepAwait::Completed(send_res) =
            await_or_cancel(cancel, send_child_tx(&ckb_client, &built.tx)).await
        else {
            return;
        };
        match send_res {
            Ok(()) => {
                let release_inputs =
                    match reconcile_pending_child(&mut target, Ok(Some(Status::Pending))) {
                        PendingChildResolution::Promote { release_inputs } => release_inputs,
                        _ => Vec::new(),
                    };
                persist_and_release_if_still_tracked(
                    store,
                    store_lock,
                    &mut target,
                    release_inputs,
                );
                info!(
                    parent_tx_hash = %target.parent_tx_hash,
                    %child_tx_hash,
                    child_fee = built.fee,
                    child_size = built.size,
                    bump_count = target.bump_count,
                    "Broadcast CPFP child transaction"
                );
            }
            Err(err) => {
                // Only discard `pending_child` if CKB confirms it is not in the mempool/chain.
                let SweepAwait::Completed(confirmed_res) =
                    await_rpc_or_cancel(cancel, ckb_client.get_transaction(child_tx_hash.into()))
                        .await
                else {
                    return;
                };
                let confirmed_status = confirmed_res
                    .map(|opt| opt.map(|res| res.tx_status.status))
                    .map_err(|_| ());
                match reconcile_pending_child(&mut target, confirmed_status) {
                    PendingChildResolution::Promote { release_inputs } => {
                        persist_and_release_if_still_tracked(
                            store,
                            store_lock,
                            &mut target,
                            release_inputs,
                        );
                        info!(
                            parent_tx_hash = %target.parent_tx_hash,
                            %child_tx_hash,
                            bump_count = target.bump_count,
                            "CPFP child tx confirmed in mempool after send error; promoted pending child"
                        );
                    }
                    PendingChildResolution::Discard { release_inputs } => {
                        let parent_tx_hash = target.parent_tx_hash;
                        persist_and_release_if_still_tracked(
                            store,
                            store_lock,
                            &mut target,
                            release_inputs,
                        );
                        warn!(
                            %parent_tx_hash,
                            %child_tx_hash,
                            "Failed to broadcast CPFP child tx (confirmed absent); cleared pending child and preserved current child: {err:?}"
                        );
                    }
                    PendingChildResolution::Wait => {
                        warn!(
                            parent_tx_hash = %target.parent_tx_hash,
                            %child_tx_hash,
                            "Ambiguous CPFP child tx broadcast failure; retaining pending and current child for recovery: {err:?}"
                        );
                    }
                }
            }
        }
    }
}

fn should_rollback_failed_child_broadcast(status: Result<Option<Status>, ()>) -> bool {
    matches!(
        status,
        Ok(None) | Ok(Some(Status::Rejected | Status::Unknown))
    )
}

async fn send_child_tx(
    ckb_client: &CkbRpcAsyncClient,
    tx: &TransactionView,
) -> Result<(), anyhow::Error> {
    match with_ckb_rpc_timeout_raw(ckb_client.send_transaction(tx.data().into(), None)).await {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(RpcError::Rpc(e))) if e.code.code() == -1107 => Ok(()),
        Ok(Err(err)) => Err(err.into()),
        Err(()) => Err(anyhow!("CKB send_transaction timed out")),
    }
}

fn cleanup_target_locked<S: SweeperStore>(store: &S, target: &BumpTarget) {
    // Delete the persisted target BEFORE releasing its sweeper holds so a concurrent
    // tick or wallet pick cannot observe released holds while the row still exists.
    store.delete_bump_target(&target.parent_tx_hash);
    held_cells::release_all_for_sweeper(target.parent_tx_hash);
}

fn cleanup_target<S: SweeperStore>(store: &S, store_lock: &Mutex<()>, target: &BumpTarget) {
    let _guard = store_lock.lock();
    cleanup_target_locked(store, target);
}
