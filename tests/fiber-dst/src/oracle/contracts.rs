//! Cross-module protocol contract oracles (`CrossModuleContractOracle`).
//!
//! Enforces three universal protocol invariants across module boundaries without modifying
//! production business logic:
//! 1. **Settlement Transition Consistency**: Every confirmed spend of a `CommitmentLock` cell
//!    must agree between its output layout (residual `CommitmentLock` output) and
//!    `classify_settlement_transition` (`Successor` vs `Terminal`/`Revocation`), and any
//!    residual `CommitmentLock` output must satisfy `occupied_capacity`.
//! 2. **On-Chain Resolution & Post-Reorg Close Consistency**:
//!    - An explicit on-chain timeout (`OnChainTlcSettlement { preimage: None }`) must never
//!      be counted to push an invoice into `CkbInvoiceStatus::Paid` (accounting for pruned
//!      legitimate off-chain fulfills via `simulation::pruned_final_received_fulfills`).
//!    - Once a channel's on-chain funding spend is a confirmed cooperative close and the node
//!      has closed the channel, its persisted `shutdown_transaction_hash` must match the
//!      confirmed cooperative close tx and its state must reflect `CloseFlags::COOPERATIVE`
//!      without `WAITING_ONCHAIN_SETTLEMENT`.
//! 3. **Relay Timelock Safety Floor**: Every live forwarded TLC pair `(inbound_received,
//!    outbound_offered)` must preserve `inbound.expiry - outbound.expiry >= tlc_expiry_delay(
//!    inbound.commitment_delay_epoch)` and `>= MIN_TLC_EXPIRY_DELTA`.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{bail, Result};
use ckb_types::core::{Capacity, EpochNumberWithFraction};
use ckb_types::packed::{Byte32, CellOutput};
use ckb_types::prelude::*;
use fnn::ckb::contracts::{get_script_by_contract, Contract};
use fnn::fiber::channel::{ChannelActorState, ChannelActorStateStore};
use fnn::fiber::config::MIN_TLC_EXPIRY_DELTA;
use fnn::fiber::{ChannelState, Hash256, Pubkey};
use fnn::fiber_types::{CloseFlags, RemoveTlcReason, TLCId};
use fnn::invoice::{CkbInvoiceStatus, InvoiceStore};
use fnn::lsp::TenantRegistryStore;
use fnn::simulation::{self, SimSettlementTransition};
use fnn::store::{NodeNamespace, Store};

use super::CoverageTracker;
use crate::harness::Harness;
use crate::host::NAMES;

pub(crate) struct CrossModuleContractOracle;

impl CrossModuleContractOracle {
    /// Run all 3 cross-module protocol contract audits across the simulated cluster.
    pub(crate) fn audit(harness: &Harness, coverage: &CoverageTracker) -> Result<()> {
        let _suppress = simulation::MarkSuppressionGuard::new();
        Self::audit_settlement_transitions(harness, coverage)?;
        Self::audit_stores(harness, coverage)?;
        coverage.hit("global_oracle_cross_module_contracts_checked");
        Ok(())
    }

    /// Contract 1: Bidirectional consistency between settlement output layout and
    /// `classify_settlement_transition`, plus `occupied_capacity` on residual `CommitmentLock`.
    pub(crate) fn audit_settlement_transitions(
        harness: &Harness,
        coverage: &CoverageTracker,
    ) -> Result<()> {
        let commit_code_hash = get_script_by_contract(Contract::CommitmentLock, &[]).code_hash();
        let spends = harness.chain.confirmed_commitment_settlement_spends();
        for (tx_hash, input_idx, input_cell, input_data, tx) in spends {
            Self::verify_single_settlement_transition(
                tx_hash,
                input_idx,
                &input_cell,
                &input_data,
                &tx,
                &commit_code_hash,
                coverage,
            )?;
        }
        Ok(())
    }

    pub(crate) fn verify_single_settlement_transition(
        tx_hash: Hash256,
        witness_index: usize,
        input_cell: &CellOutput,
        input_data: &[u8],
        tx: &ckb_types::core::TransactionView,
        commit_code_hash: &Byte32,
        coverage: &CoverageTracker,
    ) -> Result<()> {
        let any_output_is_commitment = tx
            .outputs()
            .into_iter()
            .any(|out| out.lock().code_hash() == *commit_code_hash);
        let transition = simulation::classify_settlement_transition(
            input_cell,
            input_data,
            &tx.data(),
            witness_index,
        );
        match transition {
            SimSettlementTransition::Successor => {
                if let Some(out0) = tx.outputs().get(0) {
                    let cap: u64 = out0.capacity().unpack();
                    let data_len = tx
                        .outputs_data()
                        .get(0)
                        .map(|d| d.raw_data().len())
                        .unwrap_or(0);
                    let occupied = out0
                        .occupied_capacity(Capacity::bytes(data_len)?)?
                        .as_u64();
                    if cap < occupied {
                        coverage
                            .record_never_violation("never:contract_settlement_transition_mismatch");
                        bail!(
                            "CrossModuleContractOracle: settlement tx {tx_hash} residual \
                             CommitmentLock outputs[0] capacity {cap} < occupied_capacity {occupied}"
                        );
                    }
                }
            }
            SimSettlementTransition::Terminal => {
                if any_output_is_commitment {
                    coverage.record_never_violation("never:contract_settlement_transition_mismatch");
                    bail!(
                        "CrossModuleContractOracle: settlement tx {tx_hash} leaves a residual \
                         CommitmentLock output yet classify_settlement_transition returned \
                         Terminal (would orphan remaining HTLCs/funds)"
                    );
                }
            }
            SimSettlementTransition::Revocation => {
                if any_output_is_commitment {
                    coverage.record_never_violation("never:contract_settlement_transition_mismatch");
                    bail!(
                        "CrossModuleContractOracle: revocation tx {tx_hash} unexpectedly leaves a \
                         CommitmentLock output"
                    );
                }
            }
            SimSettlementTransition::Invalid(reason) => {
                coverage.record_never_violation("never:contract_settlement_transition_mismatch");
                bail!(
                    "CrossModuleContractOracle: confirmed settlement tx {tx_hash} classified as \
                     Invalid({reason})"
                );
            }
        }
        coverage.hit("contract_oracle_settlement_transition_checked");
        Ok(())
    }

    fn audit_stores(harness: &Harness, coverage: &CoverageTracker) -> Result<()> {
        for (node, name) in NAMES.iter().enumerate().take(harness.peers.len()) {
            if !harness.node_available(node) {
                continue;
            }
            if let Ok(store) = harness.store(node) {
                Self::audit_store_contracts(
                    name,
                    Some(harness.peers[node]),
                    &store,
                    Some(&harness.chain),
                    coverage,
                )?;
            }
        }
        if let Some(lsp_node) = harness.lsp_node {
            if harness.node_available(lsp_node) {
                if let Ok(store) = harness.store(lsp_node) {
                    let lsp_meta = store.namespaced(NodeNamespace::lsp_metadata());
                    let tenant_pubkeys: Vec<(NodeNamespace, Pubkey)> = lsp_meta
                        .list_tenants()
                        .unwrap_or_default()
                        .into_iter()
                        .map(|t| {
                            (
                                NodeNamespace::hosted_tenant(t.tenant_id.as_str()),
                                t.tenant_pubkey,
                            )
                        })
                        .collect();
                    for ns in store.hosted_tenant_namespaces() {
                        let tstore = store.namespaced(ns.clone());
                        let tenant_pk = tenant_pubkeys
                            .iter()
                            .find(|(k, _)| *k == ns)
                            .map(|(_, pk)| *pk);
                        Self::audit_store_contracts(
                            &format!("tenant:{ns:?}"),
                            tenant_pk,
                            &tstore,
                            Some(&harness.chain),
                            coverage,
                        )?;
                    }
                }
            }
        }
        Ok(())
    }

    pub(crate) fn audit_store_contracts(
        scope: &str,
        node_pubkey: Option<Pubkey>,
        store: &Store,
        chain: Option<&crate::chain::SimulatedChain>,
        coverage: &CoverageTracker,
    ) -> Result<()> {
        let channels: BTreeMap<Hash256, ChannelActorState> = store
            .get_all_channel_states()
            .into_iter()
            .map(|st| (st.get_id(), st))
            .collect();

        // Contract 2A: Explicit on-chain timeout (`preimage: None`) must never push an invoice
        // into `CkbInvoiceStatus::Paid`.
        Self::audit_onchain_timeout_never_pays_invoice(scope, node_pubkey, store, &channels, coverage)?;

        // Contract 2B: When a channel's canonical on-chain funding spend is a confirmed
        // cooperative close and the node has closed the channel, persisted state and
        // `shutdown_transaction_hash` must agree with the cooperative close (catches stale
        // force-close hashes or stuck `WAITING_ONCHAIN_SETTLEMENT` after a conflicting reorg).
        if let Some(chain) = chain {
            for ch in channels.values() {
                if !matches!(ch.state, ChannelState::Closed(_))
                    && ch.shutdown_transaction_hash.is_none()
                {
                    continue;
                }
                let canonical_coop_tx = ch
                    .get_funding_transaction_outpoint()
                    .and_then(|op| chain.funding_spend(op.tx_hash().into()))
                    .filter(|&spend_tx| chain.is_cooperative_close_tx(spend_tx))
                    .or_else(|| {
                        ch.shutdown_transaction_hash
                            .as_ref()
                            .map(|h| Hash256::from(h.clone()))
                            .filter(|&tx| chain.is_cooperative_close_tx(tx))
                    });
                if let Some(coop_tx) = canonical_coop_tx {
                    Self::verify_cooperative_close_state(
                        scope,
                        ch.get_id(),
                        ch.state,
                        ch.shutdown_transaction_hash
                            .as_ref()
                            .map(|h| Hash256::from(h.clone())),
                        coop_tx,
                        coverage,
                    )?;
                }
            }
        }

        // Contract 3: Every live forwarded relay TLC pair must respect inbound
        // `commitment_delay_epoch` safety floor and `MIN_TLC_EXPIRY_DELTA`.
        Self::audit_relay_timelock_floor(scope, &channels, coverage)?;
        Ok(())
    }

    pub(crate) fn verify_cooperative_close_state(
        scope: &str,
        channel_id: Hash256,
        state: ChannelState,
        persisted_shutdown_tx: Option<Hash256>,
        canonical_coop_tx: Hash256,
        coverage: &CoverageTracker,
    ) -> Result<()> {
        if persisted_shutdown_tx != Some(canonical_coop_tx) {
            coverage.record_never_violation("never:contract_coop_close_state_mismatch");
            bail!(
                "CrossModuleContractOracle: {scope} channel {channel_id} canonical cooperative \
                 close tx is {canonical_coop_tx} but persisted shutdown_transaction_hash is \
                 {persisted_shutdown_tx:?} (stale post-reorg close hash)"
            );
        }
        match state {
            ChannelState::Closed(flags)
                if flags.contains(CloseFlags::COOPERATIVE)
                    && !flags.contains(CloseFlags::WAITING_ONCHAIN_SETTLEMENT) =>
            {
                coverage.hit("contract_oracle_coop_close_state_checked");
                Ok(())
            }
            other => {
                coverage.record_never_violation("never:contract_coop_close_state_mismatch");
                bail!(
                    "CrossModuleContractOracle: {scope} channel {channel_id} has confirmed \
                     cooperative close tx {canonical_coop_tx} but persisted state is {other:?} \
                     (expected Closed(COOPERATIVE) without WAITING_ONCHAIN_SETTLEMENT)"
                );
            }
        }
    }

    pub(crate) fn audit_onchain_timeout_never_pays_invoice(
        scope: &str,
        node_pubkey: Option<Pubkey>,
        store: &Store,
        channels: &BTreeMap<Hash256, ChannelActorState>,
        coverage: &CoverageTracker,
    ) -> Result<()> {
        for (payment_hash, status) in simulation::all_invoice_statuses(store) {
            if status != CkbInvoiceStatus::Paid {
                continue;
            }
            let Some(invoice) = store.get_invoice(&payment_hash) else {
                continue;
            };
            let mut timed_out_count = 0usize;
            let mut legitimate_fulfilled_sum = 0u128;
            let mut declared_total: Option<u128> = None;
            let mut counted_tlcs: BTreeSet<(Hash256, u64)> = BTreeSet::new();

            for ch in channels.values() {
                for tlc in &ch.tlc_state.received_tlcs.tlcs {
                    if tlc.payment_hash != payment_hash || tlc.forwarding_tlc.is_some() {
                        continue;
                    }
                    if let Some(total) = tlc.total_amount {
                        declared_total = Some(declared_total.map_or(total, |prev| prev.max(total)));
                    }
                    let onchain = store.get_onchain_tlc_settlement(
                        &ch.get_id(),
                        tlc.tlc_id,
                        &payment_hash,
                    );
                    if let Some(settlement) = onchain {
                        if settlement.preimage.is_none() {
                            timed_out_count += 1;
                            continue;
                        }
                        if counted_tlcs.insert((ch.get_id(), tlc.tlc_id.into())) {
                            legitimate_fulfilled_sum =
                                legitimate_fulfilled_sum.saturating_add(tlc.amount);
                        }
                        continue;
                    }
                    if matches!(tlc.removed_reason, Some(RemoveTlcReason::RemoveTlcFulfill(_)))
                        && counted_tlcs.insert((ch.get_id(), tlc.tlc_id.into()))
                    {
                        legitimate_fulfilled_sum =
                            legitimate_fulfilled_sum.saturating_add(tlc.amount);
                    }
                }
            }

            // Include legitimately fulfilled received TLCs that were already pruned from open
            // channels by `clean_up_failed_tlcs`, avoiding false positives on retried invoices.
            if let Some(pubkey) = node_pubkey {
                for entry in simulation::pruned_final_received_fulfills(pubkey, payment_hash) {
                    if let Some(total) = entry.total_amount {
                        declared_total = Some(declared_total.map_or(total, |prev| prev.max(total)));
                    }
                    if counted_tlcs.insert((entry.channel, entry.tlc_id)) {
                        legitimate_fulfilled_sum =
                            legitimate_fulfilled_sum.saturating_add(entry.amount);
                    }
                }
            }

            if timed_out_count > 0 {
                let required = invoice.amount().or(declared_total).unwrap_or(1);
                Self::verify_invoice_timeout_vs_paid(
                    scope,
                    payment_hash,
                    timed_out_count,
                    legitimate_fulfilled_sum,
                    required,
                    coverage,
                )?;
            }
        }
        Ok(())
    }

    pub(crate) fn verify_invoice_timeout_vs_paid(
        scope: &str,
        payment_hash: Hash256,
        timed_out_count: usize,
        legitimate_fulfilled_sum: u128,
        required: u128,
        coverage: &CoverageTracker,
    ) -> Result<()> {
        if timed_out_count > 0 && legitimate_fulfilled_sum < required {
            coverage.record_never_violation("never:contract_timeout_paid_invoice");
            bail!(
                "CrossModuleContractOracle: {scope} invoice {payment_hash} is Paid despite \
                 {timed_out_count} on-chain timed-out TLC(s) (preimage=None) leaving only \
                 legitimate_fulfilled_sum={legitimate_fulfilled_sum} < required={required}"
            );
        }
        if timed_out_count > 0 {
            coverage.hit("contract_oracle_onchain_timeout_invoice_checked");
        }
        Ok(())
    }

    pub(crate) fn audit_relay_timelock_floor(
        scope: &str,
        channels: &BTreeMap<Hash256, ChannelActorState>,
        coverage: &CoverageTracker,
    ) -> Result<()> {
        for in_ch in channels.values() {
            let inbound_floor = simulation::tlc_expiry_delay(
                &EpochNumberWithFraction::from_full_value(in_ch.commitment_delay_epoch),
            );
            let required_delta = inbound_floor.max(MIN_TLC_EXPIRY_DELTA);
            for in_tlc in &in_ch.tlc_state.received_tlcs.tlcs {
                if in_tlc.removed_reason.is_some() {
                    continue;
                }
                let Some((out_ch_id, out_tlc_id)) = in_tlc.forwarding_tlc else {
                    continue;
                };
                let Some(out_ch) = channels.get(&out_ch_id) else {
                    continue;
                };
                let Some(out_tlc) = out_ch
                    .tlc_state
                    .offered_tlcs
                    .tlcs
                    .iter()
                    .find(|t| t.tlc_id == TLCId::Offered(out_tlc_id))
                else {
                    continue;
                };
                if in_ch.commitment_delay_epoch != out_ch.commitment_delay_epoch {
                    coverage.hit("heterogeneous_inbound_delay_relay");
                }
                Self::verify_relay_timelock_pair(
                    scope,
                    in_ch.get_id(),
                    out_ch_id,
                    in_tlc.expiry,
                    out_tlc.expiry,
                    required_delta,
                    coverage,
                )?;
            }
        }
        Ok(())
    }

    pub(crate) fn verify_relay_timelock_pair(
        scope: &str,
        in_ch_id: Hash256,
        out_ch_id: Hash256,
        inbound_expiry: u64,
        outbound_expiry: u64,
        required_delta: u64,
        coverage: &CoverageTracker,
    ) -> Result<()> {
        let Some(delta) = inbound_expiry.checked_sub(outbound_expiry) else {
            coverage.record_never_violation("never:contract_relay_timelock_floor_violated");
            bail!(
                "CrossModuleContractOracle: {scope} relay {in_ch_id} -> {out_ch_id} has inverted \
                 expiry (inbound={inbound_expiry} < outbound={outbound_expiry})"
            );
        };
        if delta < required_delta {
            coverage.record_never_violation("never:contract_relay_timelock_floor_violated");
            bail!(
                "CrossModuleContractOracle: {scope} relay {in_ch_id} -> {out_ch_id} expiry delta \
                 {delta}ms < inbound safety floor {required_delta}ms"
            );
        }
        coverage.hit("contract_oracle_relay_timelock_floor_checked");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use ckb_hash::blake2b_256;
    use ckb_types::core::{EpochNumberWithFraction, TransactionBuilder};
    use ckb_types::packed::{Byte32, Bytes, CellInput, CellOutput, OutPoint, Script};
    use ckb_types::prelude::*;
    use fnn::fiber::config::MIN_TLC_EXPIRY_DELTA;
    use fnn::fiber::{ChannelState, Hash256};
    use fnn::fiber_types::CloseFlags;
    use fnn::simulation;

    use super::{CoverageTracker, CrossModuleContractOracle};

    #[test]
    fn sabotage_terminal_balance_sweep_leaving_commitment_output_fails_contract_oracle() {
        let commit_code_hash = Byte32::new([0x55; 32]);

        // Construct a valid raw V2 SettlementWitness for a Terminal balance unlock
        // (`unlock_count=1`, `pending_htlc_count=0`, `other_slot=[0;20]` -> Terminal):
        //   [0..16]  XUDT_COMPATIBLE_WITNESS (16 zero bytes)
        //   [16]     unlock_count = 1
        //   [17]     pending_htlc_count = 0
        //   [18..38] settlement_remote_pubkey_hash = [0; 20] (other_slot already settled)
        //   [38..54] settlement_remote_amount = 0u128
        //   [54..74] settlement_local_pubkey_hash = [0x33; 20]
        //   [74..90] settlement_local_amount = 500_000_000_000u128
        //   --- body_end = 90 - 16 = 74 ---
        //   [90]     unlock_type = 0xFF (balance unlock)
        //   [91]     with_preimage = 0x00
        //   [92..157] 65-byte signature
        let mut witness_bytes =
            fnn::fiber_types::channel_v2_validation::XUDT_COMPATIBLE_WITNESS.to_vec();
        witness_bytes.push(1); // unlock_count
        witness_bytes.push(0); // pending_htlc_count
        witness_bytes.extend_from_slice(&[0u8; 20]); // settlement_remote_pubkey_hash == [0;20]
        witness_bytes.extend_from_slice(&0u128.to_le_bytes()); // settlement_remote_amount
        witness_bytes.extend_from_slice(&[0x33u8; 20]); // settlement_local_pubkey_hash
        witness_bytes.extend_from_slice(&500_000_000_000u128.to_le_bytes()); // settlement_local_amount
        let witness_body_hash = blake2b_256(&witness_bytes[17..90]);
        witness_bytes.push(0xFF); // unlock_type = balance unlock
        witness_bytes.push(0x00); // with_preimage = false
        witness_bytes.extend_from_slice(&[0u8; 65]); // dummy sig

        // V2 commitment lock args (58 bytes):
        //   [0..36]  prefix
        //   [36..56] blake160(&witness_body[1..body_end])
        //   [56]     flags = 0x00
        //   [57]     valid ChannelFeatures = 0x01
        let mut in_args = [0x11u8; 58];
        in_args[36..56].copy_from_slice(&witness_body_hash[..20]);
        in_args[56] = 0x00;
        in_args[57] = 0x01;
        let commit_lock = Script::new_builder()
            .code_hash(commit_code_hash.clone())
            .args(in_args.pack())
            .build();
        let input_cell = CellOutput::new_builder()
            .capacity(500_000_000_000u64)
            .lock(commit_lock.clone())
            .build();

        let bad_tx = TransactionBuilder::default()
            .input(CellInput::new(OutPoint::default(), 0))
            .output(
                CellOutput::new_builder()
                    .capacity(100_000_000_000u64)
                    .lock(commit_lock)
                    .build(),
            )
            .output_data(Bytes::default())
            .witness(ckb_types::bytes::Bytes::from(witness_bytes).pack())
            .build();

        assert_eq!(
            simulation::classify_settlement_transition(&input_cell, &[], &bad_tx.data(), 0),
            simulation::SimSettlementTransition::Terminal,
            "fixture must genuinely classify as Terminal"
        );

        let coverage = CoverageTracker::default();
        let err = CrossModuleContractOracle::verify_single_settlement_transition(
            Hash256::from([0xaa; 32]),
            0,
            &input_cell,
            &[],
            &bad_tx,
            &commit_code_hash,
            &coverage,
        )
        .expect_err("Terminal transition leaving residual CommitmentLock output must fail");
        assert!(
            err.to_string().contains("returned Terminal"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn sabotage_stale_post_reorg_coop_close_state_fails_contract_oracle() {
        let coverage = CoverageTracker::default();
        let channel_id = Hash256::from([0x10; 32]);
        let old_force_close = Hash256::from([0x20; 32]);
        let canonical_coop = Hash256::from([0x30; 32]);

        // Stale shutdown_transaction_hash after conflicting reorg to cooperative close must fail.
        let err = CrossModuleContractOracle::verify_cooperative_close_state(
            "node A",
            channel_id,
            ChannelState::Closed(
                CloseFlags::UNCOOPERATIVE_LOCAL | CloseFlags::WAITING_ONCHAIN_SETTLEMENT,
            ),
            Some(old_force_close),
            canonical_coop,
            &coverage,
        )
        .expect_err("stale post-reorg shutdown_transaction_hash must fail");
        assert!(
            err.to_string().contains("stale post-reorg close hash"),
            "unexpected error: {err}"
        );

        // Matching tx hash but stuck in WAITING_ONCHAIN_SETTLEMENT must also fail.
        let err = CrossModuleContractOracle::verify_cooperative_close_state(
            "node A",
            channel_id,
            ChannelState::Closed(CloseFlags::COOPERATIVE | CloseFlags::WAITING_ONCHAIN_SETTLEMENT),
            Some(canonical_coop),
            canonical_coop,
            &coverage,
        )
        .expect_err("WAITING_ONCHAIN_SETTLEMENT on cooperative close must fail");
        assert!(
            err.to_string().contains("expected Closed(COOPERATIVE)"),
            "unexpected error: {err}"
        );

        // Clean Closed(COOPERATIVE) with matching hash must pass.
        CrossModuleContractOracle::verify_cooperative_close_state(
            "node A",
            channel_id,
            ChannelState::Closed(CloseFlags::COOPERATIVE),
            Some(canonical_coop),
            canonical_coop,
            &coverage,
        )
        .expect("consistent cooperative close state must pass");
    }

    #[test]
    fn sabotage_relay_expiry_delta_below_inbound_commitment_delay_fails_contract_oracle() {
        let inbound_delay_epoch = EpochNumberWithFraction::new(6, 0, 1).full_value();
        let inbound_floor =
            simulation::tlc_expiry_delay(&EpochNumberWithFraction::from_full_value(
                inbound_delay_epoch,
            ));
        assert!(inbound_floor > 0, "inbound_floor must be non-zero");
        let required_delta = inbound_floor.max(MIN_TLC_EXPIRY_DELTA);
        let outbound_expiry = 1_700_000_000_000u64;
        let bad_inbound_expiry = outbound_expiry + required_delta.saturating_sub(1);
        let coverage = CoverageTracker::default();

        let err = CrossModuleContractOracle::verify_relay_timelock_pair(
            "node B",
            Hash256::from([0x01; 32]),
            Hash256::from([0x02; 32]),
            bad_inbound_expiry,
            outbound_expiry,
            required_delta,
            &coverage,
        )
        .expect_err("relay delta below inbound commitment_delay_epoch floor must fail");
        assert!(
            err.to_string().contains("inbound safety floor"),
            "unexpected error: {err}"
        );

        CrossModuleContractOracle::verify_relay_timelock_pair(
            "node B",
            Hash256::from([0x01; 32]),
            Hash256::from([0x02; 32]),
            outbound_expiry + required_delta,
            outbound_expiry,
            required_delta,
            &coverage,
        )
        .expect("relay delta meeting inbound safety floor must pass");
    }

    #[test]
    fn sabotage_onchain_timeout_paid_invoice_fails_contract_oracle() {
        let coverage = CoverageTracker::default();
        let err = CrossModuleContractOracle::verify_invoice_timeout_vs_paid(
            "node C",
            Hash256::from([0x99; 32]),
            1,
            500,
            1000,
            &coverage,
        )
        .expect_err("on-chain timed-out shard must not satisfy Paid invoice");
        assert!(
            err.to_string().contains("on-chain timed-out TLC(s)"),
            "unexpected error: {err}"
        );

        CrossModuleContractOracle::verify_invoice_timeout_vs_paid(
            "node C",
            Hash256::from([0x99; 32]),
            1,
            1000,
            1000,
            &coverage,
        )
        .expect("fully satisfied invoice with unrelated timed-out attempt must pass");
    }
}
