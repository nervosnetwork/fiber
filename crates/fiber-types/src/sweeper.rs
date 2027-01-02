//! Persistent data structures for the CPFP + child-RBF fee sweeper.

use ckb_types::packed::OutPoint;
use serde::{Deserialize, Serialize};

use crate::Hash256;

/// An extra local wallet cell added to a CPFP child transaction when the parent's
/// bumpable output alone does not have enough excess capacity to cover the target fee.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtraFeeInput {
    /// Transaction hash that created the extra fee cell.
    pub tx_hash: Hash256,
    /// Output index of the extra fee cell within its creating transaction.
    pub index: u32,
    /// Capacity of the extra fee cell in shannons.
    pub capacity: u64,
}

impl ExtraFeeInput {
    /// Return the CKB [`OutPoint`] referencing this extra fee cell.
    pub fn out_point(&self) -> OutPoint {
        OutPoint::new(self.tx_hash.into(), self.index)
    }
}

/// State of the latest CPFP child transaction broadcast for a [`BumpTarget`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChildBumpState {
    /// Hash of the CPFP child transaction.
    pub tx_hash: Hash256,
    /// Fee paid by the CPFP child transaction in shannons.
    pub fee: u64,
    /// Serialized size of the CPFP child transaction in bytes (`serialized_size_in_block`).
    pub size: u64,
    /// Extra local wallet cells spent alongside the parent's bumpable output.
    pub extra_fee_inputs: Vec<ExtraFeeInput>,
    /// Unix timestamp in milliseconds when this child transaction was broadcast.
    pub sent_at_ms: u64,
}

/// Persisted record of an unconfirmed parent transaction eligible for CPFP fee bumping.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BumpTarget {
    /// Hash of the unconfirmed parent transaction being monitored.
    pub parent_tx_hash: Hash256,
    /// Serialized size of the parent transaction in bytes (`serialized_size_in_block`).
    pub parent_size: u64,
    /// Known fee of the parent transaction in shannons, or `None` if backfilled later from RPC.
    pub parent_fee: Option<u64>,
    /// Output index of the local pure-CKB cell in the parent transaction spent by CPFP children.
    pub bump_output_index: u32,
    /// Capacity in shannons of the bumpable local output in the parent transaction.
    pub bump_output_capacity: u64,
    /// Optional watched parent input (e.g. a commitment cell outpoint for watchtower txs)
    /// used to detect that an in-flight transaction already exists for the same input.
    pub tracked_input: Option<(Hash256, u32)>,
    /// True when the parent tx is a watchtower revocation (penalty) transaction.
    /// Used so an in-flight settlement never suppresses a higher-priority revocation claim.
    pub is_revocation: bool,
    /// True when CPFP fee bumping has been suppressed for this target (e.g. an obsolete
    /// settlement superseded by a watchtower revocation). Suppressed targets are no longer
    /// bumped, but remain persisted for revocation RBF conflict lookup and lifecycle cleanup
    /// until explicitly removed or confirmed/evicted.
    pub suppressed: bool,
    /// Unix timestamp in milliseconds when the parent transaction was registered.
    pub registered_at_ms: u64,
    /// Number of CPFP child bumps that have been accepted into the mempool/chain.
    pub bump_count: u32,
    /// Latest CPFP child transaction known to be active in the mempool/chain.
    pub current_child: Option<ChildBumpState>,
    /// Candidate replacement child persisted before `send_transaction` so an ambiguous
    /// RPC timeout or crash never overwrites `current_child` before mempool acceptance.
    pub pending_child: Option<ChildBumpState>,
    /// Timestamp (ms) when `Status::Unknown` / `None` was first observed for the parent tx.
    /// Reset to `None` whenever the parent is seen in the pool or chain, so a late shallow
    /// reorg always gets the full `unknown_grace_ms` window.
    pub unknown_since_ms: Option<u64>,
}
