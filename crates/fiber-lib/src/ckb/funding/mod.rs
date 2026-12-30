mod funding_tx;
mod limits;

pub(crate) use limits::validate_peer_funding_tx_complexity;

#[cfg(test)]
pub(crate) use limits::{
    MAX_PEER_ADDED_CELL_DEPS, MAX_PEER_ADDED_FUNDING_INPUTS, MAX_PEER_ADDED_FUNDING_OUTPUTS,
    MAX_PEER_FUNDING_TX_SERIALIZED_SIZE,
};

#[cfg(test)]
pub(crate) use funding_tx::map_tx_builder_error;
pub(crate) use funding_tx::{
    funding_tx_witnesses_complete, funding_tx_witnesses_complete_with_lock_groups,
    is_secp_sighash_placeholder_witness, lock_group_leading_witness_indices,
    validate_post_broadcast_funding_witnesses, FundingContext, LiveCellsExclusionMap,
};
#[cfg(test)]
pub(crate) use funding_tx::{
    secp_sighash_placeholder_witness, verify_peer_funding_contribution, FundingTxBuilder,
    PeerInputCell, SECP_SIGHASH_PLACEHOLDER_SIGNATURE_BYTES,
};
pub use funding_tx::{FundingRequest, FundingTx};
