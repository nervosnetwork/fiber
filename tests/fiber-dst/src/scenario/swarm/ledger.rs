use std::collections::{BTreeMap, BTreeSet};

use anyhow::{bail, ensure, Context, Result};
use fnn::fiber::channel::{ChannelActorState, ChannelActorStateStore};
use fnn::fiber::graph::NetworkGraphStateStore;
use fnn::fiber::payment::PaymentSessionExt;
use fnn::fiber::{
    AppliedFlags, Attempt, ChannelConnectivityState, ChannelState, Hash256, PaymentStatus, Pubkey,
};
use fnn::fiber_types::{CloseFlags, RemoveTlcReason, TlcErrorCode};
use fnn::invoice::{CkbInvoiceStatus, InvoiceStore};
use fnn::simulation::{self, TlcSettlement};

use crate::host::NAMES;
use crate::oracle::CachedChannelStore;

use super::{Admission, Driver, Edge, HoldAction, HoldPlan, Kind, Payment};

/// A channel's TLC counter is scoped to the offering endpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct TlcKey {
    channel: Hash256,
    from: usize,
    id: u64,
}

#[derive(Default)]
struct Fulfillment {
    offered: Option<TlcSettlement>,
    received: Option<TlcSettlement>,
}

struct InvoiceIntent {
    sender: usize,
    recipient: usize,
    amount: u128,
    delivered: u128,
    started_shards: BTreeSet<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct AuditedClose {
    close_tx: Hash256,
    settlements: BTreeSet<Hash256>,
    is_coop: bool,
}

pub(super) struct Ledger {
    pub(super) edges: Vec<Edge>,
    balances: Vec<[u128; 2]>,
    high_water: Vec<[(u64, u64, u64, u64); 2]>,
    final_payment_statuses: BTreeMap<(usize, Hash256), PaymentStatus>,
    final_invoice_statuses: BTreeMap<(usize, Hash256), CkbInvoiceStatus>,
    node_available_prev: Vec<bool>,
    observe_calls: u64,
    payments: BTreeMap<Hash256, InvoiceIntent>,
    tlcs: BTreeMap<TlcKey, Fulfillment>,
    tlcs_by_payment: BTreeMap<Hash256, BTreeSet<TlcKey>>,
    fulfillment_count: usize,
    consumed: BTreeSet<TlcKey>,
    closed: BTreeMap<Hash256, AuditedClose>,
}

impl Ledger {
    pub(super) fn new(edges: &[Edge]) -> Self {
        Self {
            edges: edges.to_vec(),
            balances: edges.iter().map(|edge| edge.before).collect(),
            high_water: vec![[(0, 0, 0, 0); 2]; edges.len()],
            final_payment_statuses: BTreeMap::new(),
            final_invoice_statuses: BTreeMap::new(),
            node_available_prev: Vec::new(),
            observe_calls: 0,
            payments: BTreeMap::new(),
            tlcs: BTreeMap::new(),
            tlcs_by_payment: BTreeMap::new(),
            fulfillment_count: 0,
            consumed: BTreeSet::new(),
            closed: BTreeMap::new(),
        }
    }

    pub(super) fn add_edge(&mut self, edge: Edge) {
        if self.edges.iter().any(|e| e.channel == edge.channel) {
            return;
        }
        self.balances.push(edge.before);
        self.high_water.push([(0, 0, 0, 0); 2]);
        self.edges.push(edge);
    }

    fn close_still_canonical(&self, driver: &Driver, edge: &Edge) -> bool {
        let Some(audited) = self.closed.get(&edge.channel) else {
            return false;
        };
        if driver.runtime.chain.funding_spend(edge.funding_tx) != Some(audited.close_tx) {
            return false;
        }
        if !audited.is_coop {
            if !driver.runtime.chain.commitment_settled(audited.close_tx) {
                return false;
            }
            let current: BTreeSet<Hash256> = driver
                .runtime
                .chain
                .commitment_settlements(audited.close_tx)
                .into_iter()
                .collect();
            if current != audited.settlements {
                return false;
            }
        }
        true
    }

    pub(super) fn register(
        &mut self,
        payment: Hash256,
        sender: usize,
        recipient: usize,
        amount: u128,
    ) -> Result<()> {
        let intent = InvoiceIntent {
            sender,
            recipient,
            amount,
            delivered: 0,
            started_shards: BTreeSet::new(),
        };
        ensure!(
            self.payments.insert(payment, intent).is_none(),
            "duplicate invoice hash {payment}"
        );
        Ok(())
    }

    pub(super) fn fulfillment_count(&self) -> usize {
        self.fulfillment_count
    }

    pub(super) fn observe(&mut self, driver: &Driver) -> Result<()> {
        self.observe_inner(driver, false)
    }

    pub(super) fn observe_full(&mut self, driver: &Driver) -> Result<()> {
        self.observe_inner(driver, true)
    }

    fn observe_inner(&mut self, driver: &Driver, force_full_ryw: bool) -> Result<()> {
        for receipt in simulation::take_tlc_settlements() {
            let (key, node) = self
                .record(&driver.runtime.peers, &receipt)
                .inspect_err(|err| {
                    let msg = err.to_string();
                    if msg.contains("duplicate durable fulfillment")
                        || msg.contains("fulfilled attempt")
                        || msg.contains("overpaid invoice")
                    {
                        driver
                            .coverage
                            .record_never_violation("never:double_settlement");
                    } else if msg.contains("balance") || msg.contains("capacity") {
                        driver
                            .coverage
                            .record_never_violation("never:balance_conservation_violation");
                    }
                })?;
            driver.runtime.note(format_args!(
                "swarm fulfilled {} on {} from {} TLC {} at {} amount={}",
                receipt.payment, key.channel, NAMES[key.from], key.id, NAMES[node], receipt.amount
            ));
        }
        let edges = self.edges.clone();
        for (index, edge) in edges.iter().enumerate() {
            if self.closed.contains_key(&edge.channel) {
                if self.close_still_canonical(driver, edge) {
                    continue;
                }
                self.closed.remove(&edge.channel);
            }
            let endpoints = [edge.sender, edge.receiver];
            let [a, b] = endpoints.map(|node| driver.runtime.channel(node, &edge.channel));
            let coop_close = a.as_deref().zip(b.as_deref()).and_then(|(a, b)| {
                Self::closed_coop_tx(driver, edge, a, b).map(|tx_hash| (tx_hash, [a, b]))
            });
            if let Some((close_tx_hash, states)) = coop_close {
                self.audit_coop_close(driver, index, edge, close_tx_hash, states)?;
                self.closed.insert(
                    edge.channel,
                    AuditedClose {
                        close_tx: close_tx_hash,
                        settlements: BTreeSet::new(),
                        is_coop: true,
                    },
                );
                driver.runtime.note(format_args!(
                    "swarm audited coop-close channel={} tx={close_tx_hash}",
                    edge.channel
                ));
                continue;
            }
            let close = a.as_deref().zip(b.as_deref()).and_then(|(a, b)| {
                Self::closed_commitment(driver, edge, a, b).map(|commitment| (commitment, [a, b]))
            });
            if let Some((commitment, states)) = close {
                self.audit_close(driver, index, edge, commitment, states)?;
                let settlements = driver
                    .runtime
                    .chain
                    .commitment_settlements(commitment)
                    .into_iter()
                    .collect();
                self.closed.insert(
                    edge.channel,
                    AuditedClose {
                        close_tx: commitment,
                        settlements,
                        is_coop: false,
                    },
                );
                driver.runtime.note(format_args!(
                    "swarm audited close channel={} commitment={commitment}",
                    edge.channel
                ));
                continue;
            }
            let balances = self.balances[index];
            let capacity: u128 = edge.before.iter().sum();
            for (side, (node, state)) in endpoints.into_iter().zip([a, b]).enumerate() {
                if let Some(state) = state {
                    let local = state.get_local_balance();
                    let remote = state.get_remote_balance();
                    if local != balances[side] || remote != capacity - balances[side] {
                        driver
                            .coverage
                            .record_never_violation("never:balance_conservation_violation");
                        anyhow::bail!(
                            "channel {} node {} balance mismatch: expected {}/{}, got {local}/{remote}",
                            edge.channel,
                            NAMES[node],
                            balances[side],
                            capacity - balances[side]
                        );
                    }
                    let cn = state.get_current_commitment_numbers();
                    let next_off = state.tlc_state.offered_tlcs.next_tlc_id;
                    let next_rec = state.tlc_state.received_tlcs.next_tlc_id;
                    let hw = &mut self.high_water[index][side];
                    if !(cn.local >= hw.0
                        && cn.remote >= hw.1
                        && next_off >= hw.2
                        && next_rec >= hw.3)
                    {
                        driver
                            .coverage
                            .record_never_violation("never:monotonicity_regression");
                        anyhow::bail!(
                            "monotonicity regression on channel {} node {}: prev={hw:?} now=({},{},{next_off},{next_rec})",
                            edge.channel,
                            NAMES[node],
                            cn.local,
                            cn.remote
                        );
                    }
                    *hw = (cn.local, cn.remote, next_off, next_rec);
                }
            }
        }
        // Monotonicity & Read-Your-Writes durability check for finalized payment & invoice
        // statuses across crashes/restarts.
        let peer_count = driver.runtime.peers.len();
        if self.node_available_prev.len() != peer_count {
            self.node_available_prev = vec![false; peer_count];
        }
        let node_available_now: Vec<bool> = (0..peer_count)
            .map(|node| driver.runtime.node_available(node))
            .collect();
        let any_node_restarted = (0..peer_count)
            .any(|node| node_available_now[node] && !self.node_available_prev[node]);
        self.observe_calls += 1;
        let large_wave = self.payments.len() > 256;
        let ultra_wave = self.payments.len() > 1000;
        let periodic_full = self
            .observe_calls
            .is_multiple_of(if large_wave { 200 } else { 50 });
        let periodic_active = self.observe_calls.is_multiple_of(if ultra_wave {
            64
        } else if large_wave {
            16
        } else {
            8
        });
        if !force_full_ryw && !periodic_full && !periodic_active && !any_node_restarted {
            self.node_available_prev = node_available_now;
            return Ok(());
        }
        let stores: Vec<Option<fnn::store::Store>> = (0..peer_count)
            .map(|node| {
                if node_available_now[node] {
                    driver.runtime.store(node).ok()
                } else {
                    None
                }
            })
            .collect();
        let cached_stores: Vec<Option<crate::oracle::CachedChannelStore<'_, fnn::store::Store>>> =
            stores
                .iter()
                .map(|s| s.as_ref().map(crate::oracle::CachedChannelStore::new))
                .collect();

        for (&payment_hash, intent) in &self.payments {
            let sender = intent.sender;
            if sender < peer_count && node_available_now[sender] {
                let sender_restarted = !self.node_available_prev[sender];
                let sender_finalized = self
                    .final_payment_statuses
                    .contains_key(&(sender, payment_hash));
                if (!sender_finalized && periodic_active)
                    || force_full_ryw
                    || periodic_full
                    || sender_restarted
                {
                    let name = NAMES[sender];
                    let status = stores[sender]
                        .as_ref()
                        .zip(cached_stores[sender].as_ref())
                        .and_then(|(store, cached)| {
                            use fnn::fiber::graph::NetworkGraphStateStore;
                            use fnn::fiber::payment::PaymentSessionExt;
                            store
                                .get_payment_session(payment_hash)
                                .map(|session| session.effective_status(cached))
                        });
                    match status {
                        Some(status) => {
                            if let Some(&prev) =
                                self.final_payment_statuses.get(&(sender, payment_hash))
                            {
                                if status != prev {
                                    driver
                                        .coverage
                                        .record_never_violation("never:monotonicity_regression");
                                    anyhow::bail!(
                                        "payment status regression on {name} payment {payment_hash}: final {prev:?} reverted to {status:?}"
                                    );
                                }
                            } else if status.is_final() {
                                self.final_payment_statuses
                                    .insert((sender, payment_hash), status);
                            }
                        }
                        None => {
                            if let Some(&prev) =
                                self.final_payment_statuses.get(&(sender, payment_hash))
                            {
                                driver
                                    .coverage
                                    .record_never_violation("never:monotonicity_regression");
                                anyhow::bail!(
                                    "payment RYW loss on {name} payment {payment_hash}: finalized {prev:?} vanished after crash/restart"
                                );
                            }
                        }
                    }
                }
            }
            let recipient = intent.recipient;
            if recipient < peer_count && node_available_now[recipient] {
                let recipient_restarted = !self.node_available_prev[recipient];
                let recipient_finalized = self
                    .final_invoice_statuses
                    .contains_key(&(recipient, payment_hash));
                if (!recipient_finalized && periodic_active)
                    || force_full_ryw
                    || periodic_full
                    || recipient_restarted
                {
                    let inv_status = stores[recipient]
                        .as_ref()
                        .and_then(|store| store.get_invoice_status(&payment_hash));
                    match inv_status {
                        Some(status) => {
                            let is_final = matches!(
                                status,
                                CkbInvoiceStatus::Paid
                                    | CkbInvoiceStatus::Cancelled
                                    | CkbInvoiceStatus::Expired
                            );
                            if let Some(&prev) =
                                self.final_invoice_statuses.get(&(recipient, payment_hash))
                            {
                                if status != prev {
                                    driver
                                        .coverage
                                        .record_never_violation("never:monotonicity_regression");
                                    anyhow::bail!(
                                        "invoice status regression on {} payment {payment_hash}: final {prev:?} reverted to {status:?}",
                                        NAMES[recipient]
                                    );
                                }
                            } else if is_final {
                                self.final_invoice_statuses
                                    .insert((recipient, payment_hash), status);
                            }
                        }
                        None => {
                            if let Some(&prev) =
                                self.final_invoice_statuses.get(&(recipient, payment_hash))
                            {
                                driver
                                    .coverage
                                    .record_never_violation("never:monotonicity_regression");
                                anyhow::bail!(
                                    "invoice RYW loss on {} payment {payment_hash}: finalized {prev:?} vanished after crash/restart",
                                    NAMES[recipient]
                                );
                            }
                        }
                    }
                }
            }
        }
        self.node_available_prev = node_available_now;
        Ok(())
    }

    fn audit_close(
        &mut self,
        driver: &Driver,
        edge_index: usize,
        edge: &Edge,
        commitment: Hash256,
        states: [&ChannelActorState; 2],
    ) -> Result<()> {
        let settlements = driver.runtime.chain.commitment_settlements(commitment);
        ensure!(
            !settlements.is_empty(),
            "no settlement spends for {commitment}"
        );
        let endpoints = [edge.sender, edge.receiver];
        let mut evidence = BTreeMap::new();
        for (side, state) in states.into_iter().enumerate() {
            let node = endpoints[side];
            let store = driver.runtime.store(node)?;
            for tlc in state.tlc_state.all_tlcs() {
                let Some(receipt) =
                    store.get_onchain_tlc_settlement(&edge.channel, tlc.tlc_id, &tlc.payment_hash)
                else {
                    continue;
                };
                ensure!(
                    settlements.contains(&receipt.tx_hash),
                    "settlement {} does not spend commitment {commitment}",
                    receipt.tx_hash
                );
                let from = endpoints[if tlc.is_offered() { side } else { 1 - side }];
                let key = TlcKey {
                    channel: edge.channel,
                    from,
                    id: tlc.id(),
                };
                let outcome = (receipt.tx_hash, receipt.preimage);
                ensure!(
                    evidence
                        .insert(key, outcome)
                        .is_none_or(|peer| peer == outcome),
                    "channel endpoints disagree on on-chain settlement for TLC {key:?}"
                );
                let Some(preimage) = receipt.preimage else {
                    driver.runtime.note(format_args!(
                        "swarm audited TLC timeout node={} channel={} payment={} spend={}",
                        NAMES[node], edge.channel, tlc.payment_hash, receipt.tx_hash
                    ));
                    continue;
                };
                ensure!(
                    Hash256::from(tlc.hash_algorithm.hash(preimage)) == tlc.payment_hash,
                    "on-chain preimage does not match payment {}",
                    tlc.payment_hash
                );
                let recorded = self.tlcs.get(&key).and_then(|fulfillment| {
                    if tlc.is_offered() {
                        fulfillment.offered.as_ref()
                    } else {
                        fulfillment.received.as_ref()
                    }
                });
                if let Some(recorded) = recorded {
                    ensure!(
                        recorded.payment == tlc.payment_hash && recorded.amount == tlc.amount,
                        "on-chain fulfillment disagrees with recorded TLC {key:?}"
                    );
                    continue;
                }
                self.record(
                    &driver.runtime.peers,
                    &TlcSettlement {
                        node: driver.runtime.peers[node],
                        channel: edge.channel,
                        id: tlc.id(),
                        offered: tlc.is_offered(),
                        payment: tlc.payment_hash,
                        amount: tlc.amount,
                        attempt: tlc.attempt_id,
                        previous: tlc.forwarding_tlc,
                    },
                )?;
                driver.runtime.note(format_args!(
                    "swarm audited TLC fulfill channel={} payment={} spend={}",
                    edge.channel, tlc.payment_hash, receipt.tx_hash
                ));
            }
        }
        // A TLC whose off-chain RemoveTlc(Fulfill) was already folded into the confirmed
        // commitment's balances before AppliedFlags::REMOVE finished has no on-chain TLC cell
        // receipt, yet both endpoints record the valid preimage in `removed_reason` and Fiber
        // reconciles it via `collect_onchain_excluded_fulfilled_tlcs`.
        let mut excluded_fulfills: BTreeMap<TlcKey, (Hash256, [Option<TlcSettlement>; 2])> =
            BTreeMap::new();
        for (side, state) in states.into_iter().enumerate() {
            let node = endpoints[side];
            for tlc in state.tlc_state.all_tlcs() {
                let from = endpoints[if tlc.is_offered() { side } else { 1 - side }];
                let key = TlcKey {
                    channel: edge.channel,
                    from,
                    id: tlc.id(),
                };
                if evidence.contains_key(&key) {
                    continue;
                }
                let already_recorded = self.tlcs.get(&key).is_some_and(|fulfillment| {
                    if tlc.is_offered() {
                        fulfillment.offered.is_some()
                    } else {
                        fulfillment.received.is_some()
                    }
                });
                if already_recorded {
                    continue;
                }
                let Some(RemoveTlcReason::RemoveTlcFulfill(fulfill)) = &tlc.removed_reason else {
                    continue;
                };
                ensure!(
                    Hash256::from(tlc.hash_algorithm.hash(fulfill.payment_preimage))
                        == tlc.payment_hash,
                    "excluded fulfillment preimage does not match payment {}",
                    tlc.payment_hash
                );
                let settlement = TlcSettlement {
                    node: driver.runtime.peers[node],
                    channel: edge.channel,
                    id: tlc.id(),
                    offered: tlc.is_offered(),
                    payment: tlc.payment_hash,
                    amount: tlc.amount,
                    attempt: tlc.attempt_id,
                    previous: tlc.forwarding_tlc,
                };
                let slot = usize::from(!tlc.is_offered());
                let entry = excluded_fulfills
                    .entry(key)
                    .or_insert_with(|| (fulfill.payment_preimage, [None, None]));
                ensure!(
                    entry.0 == fulfill.payment_preimage,
                    "channel endpoints disagree on excluded fulfillment preimage for TLC {key:?}"
                );
                entry.1[slot] = Some(settlement);
            }
        }
        for (key, (_preimage, sides)) in excluded_fulfills {
            let existing = self.tlcs.get(&key);
            let offered_present =
                sides[0].is_some() || existing.is_some_and(|item| item.offered.is_some());
            let received_present =
                sides[1].is_some() || existing.is_some_and(|item| item.received.is_some());
            if !(offered_present && received_present) {
                continue;
            }
            for settlement in sides.into_iter().flatten() {
                self.record(&driver.runtime.peers, &settlement)?;
                driver.runtime.note(format_args!(
                    "swarm audited excluded TLC fulfill channel={} payment={} commitment={commitment}",
                    edge.channel, settlement.payment
                ));
            }
        }
        // Verify exact on-chain value conservation and per-endpoint lock-script payouts across
        // confirmed commitment and settlement spends (accounting for watchtower fee inputs and
        // bounded CKB fees).
        {
            let commit_tx = driver
                .runtime
                .chain
                .confirmed_transaction(commitment)
                .with_context(|| {
                    format!(
                        "Ledger::audit_close: missing confirmed commitment tx {commitment} for channel {}",
                        edge.channel
                    )
                })?;
            use ckb_types::prelude::{Entity, Unpack};
            let mut tx_set = settlements.clone();
            tx_set.insert(commitment);

            let commit_outputs: u128 = commit_tx
                .outputs()
                .into_iter()
                .map(|o| u128::from(Unpack::<u64>::unpack(&o.capacity())))
                .sum();

            let funding_capacity: u128 = states[0]
                .get_funding_transaction_outpoint()
                .and_then(|op| driver.runtime.chain.cell_output(&op))
                .map(|out| u128::from(Unpack::<u64>::unpack(&out.capacity())))
                .with_context(|| {
                    format!(
                        "Ledger::audit_close: missing funding cell output for channel {}",
                        edge.channel
                    )
                })?;
            let commit_fee = funding_capacity.saturating_sub(commit_outputs);
            let mut consumed_internal: BTreeSet<(Hash256, u32)> = BTreeSet::new();
            let mut external_inputs_by_lock: BTreeMap<[u8; 32], u128> = BTreeMap::new();
            let mut total_external_inputs: u128 = 0;
            let mut total_settlement_fees: u128 = 0;

            for &tx_hash in &settlements {
                let tx = driver
                    .runtime
                    .chain
                    .confirmed_transaction(tx_hash)
                    .with_context(|| format!("missing confirmed settlement tx {tx_hash}"))?;
                let mut tx_in_cap: u128 = 0;
                for input_pt in tx.input_pts_iter() {
                    let prev_tx = Hash256::from(input_pt.tx_hash());
                    let prev_idx: u32 = input_pt.index().unpack();
                    let prev_out =
                        driver
                            .runtime
                            .chain
                            .cell_output(&input_pt)
                            .with_context(|| {
                                format!(
                                    "settlement {tx_hash} references unknown input {input_pt:?}"
                                )
                            })?;
                    let cap = u128::from(Unpack::<u64>::unpack(&prev_out.capacity()));
                    tx_in_cap = tx_in_cap.saturating_add(cap);
                    if tx_set.contains(&prev_tx) {
                        consumed_internal.insert((prev_tx, prev_idx));
                    } else {
                        let lock_hash: [u8; 32] = prev_out
                            .lock()
                            .calc_script_hash()
                            .as_slice()
                            .try_into()
                            .expect("32-byte script hash");
                        *external_inputs_by_lock.entry(lock_hash).or_default() += cap;
                        total_external_inputs = total_external_inputs.saturating_add(cap);
                    }
                }
                let tx_out_cap: u128 = tx
                    .outputs()
                    .into_iter()
                    .map(|o| u128::from(Unpack::<u64>::unpack(&o.capacity())))
                    .sum();
                if tx_out_cap > tx_in_cap {
                    driver
                        .coverage
                        .record_never_violation("never:balance_conservation_violation");
                    anyhow::bail!(
                        "Ledger::audit_close: settlement tx {tx_hash} inflated value (out={tx_out_cap} > in={tx_in_cap})"
                    );
                }
                let fee = tx_in_cap - tx_out_cap;
                let tx_size_bytes = tx.data().serialized_size_in_block() as u128;
                let max_rate = driver
                    .runtime
                    .chain
                    .peak_min_fee_rate()
                    .max(fnn::fiber::channel::DEFAULT_FEE_RATE)
                    .max(states[0].commitment_fee_rate)
                    .saturating_mul(2);
                let authorized_fee = u128::from(max_rate)
                    .saturating_mul(tx_size_bytes.saturating_add(512))
                    .div_ceil(1_000)
                    .saturating_add(1_000_000);
                if fee > authorized_fee {
                    driver
                        .coverage
                        .record_never_violation("never:balance_conservation_violation");
                    anyhow::bail!(
                        "Ledger::audit_close: settlement tx {tx_hash} fee {fee} exceeded authorized bound {authorized_fee} (rate={max_rate}, size={tx_size_bytes})"
                    );
                }
                total_settlement_fees = total_settlement_fees.saturating_add(fee);
            }

            let mut terminal_by_lock: BTreeMap<[u8; 32], u128> = BTreeMap::new();
            let mut total_terminal_outputs: u128 = 0;
            for &tx_hash in &tx_set {
                let tx = driver
                    .runtime
                    .chain
                    .confirmed_transaction(tx_hash)
                    .with_context(|| {
                        format!("Ledger::audit_close: missing confirmed lineage tx {tx_hash}")
                    })?;
                for (idx, output) in tx.outputs().into_iter().enumerate() {
                    if consumed_internal.contains(&(tx_hash, idx as u32)) {
                        continue;
                    }
                    let cap = u128::from(Unpack::<u64>::unpack(&output.capacity()));
                    let lock_hash: [u8; 32] = output
                        .lock()
                        .calc_script_hash()
                        .as_slice()
                        .try_into()
                        .expect("32-byte script hash");
                    *terminal_by_lock.entry(lock_hash).or_default() += cap;
                    total_terminal_outputs = total_terminal_outputs.saturating_add(cap);
                }
            }

            if total_terminal_outputs.saturating_add(total_settlement_fees)
                != commit_outputs.saturating_add(total_external_inputs)
            {
                driver
                    .coverage
                    .record_never_violation("never:balance_conservation_violation");
                anyhow::bail!(
                    "Ledger::audit_close: global on-chain conservation mismatch on channel {} commitment={commitment}: terminal={total_terminal_outputs} fees={total_settlement_fees} commit={commit_outputs} ext_in={total_external_inputs}",
                    edge.channel
                );
            }

            ensure!(
                states[0].funding_udt_type_script == states[1].funding_udt_type_script,
                "Ledger::audit_close: endpoints disagree on funding_udt_type_script for channel {}",
                edge.channel
            );
            // Per-endpoint (or shared-watchtower combined) lock-script payout check for CKB & UDT channels.
            if states[0].funding_udt_type_script.is_none() {
                if driver.is_shared_external_watchtower() {
                    let wallet_lock = crate::chain::SimulatedChain::wallet_lock_script(
                        fnn::fiber::Privkey::from([0x57; 32]),
                    );
                    let lock_hash: [u8; 32] = wallet_lock
                        .calc_script_hash()
                        .as_slice()
                        .try_into()
                        .expect("32-byte script hash");
                    let received = terminal_by_lock.get(&lock_hash).copied().unwrap_or(0);
                    let contributed = external_inputs_by_lock
                        .get(&lock_hash)
                        .copied()
                        .unwrap_or(0);
                    let Some(net_payout) = received.checked_sub(contributed) else {
                        driver
                            .coverage
                            .record_never_violation("never:balance_conservation_violation");
                        anyhow::bail!(
                            "Ledger::audit_close: shared watchtower net on-chain payout underflowed (received={received} < contributed={contributed}) on channel {}",
                            edge.channel
                        );
                    };
                    let expected_total: u128 = states
                        .iter()
                        .enumerate()
                        .map(|(side, state)| {
                            self.balances[edge_index][side]
                                .saturating_add(u128::from(state.local_reserved_ckb_amount))
                        })
                        .sum();
                    // Exact zero-slack conservation: shared watchtower net payout equals total
                    // endpoint balances + reserves minus exact on-chain commitment + settlement fees.
                    let expected_net =
                        expected_total.saturating_sub(commit_fee.saturating_add(total_settlement_fees));
                    if net_payout != expected_net {
                        driver
                            .coverage
                            .record_never_violation("never:balance_conservation_violation");
                        anyhow::bail!(
                            "Ledger::audit_close: shared watchtower exact payout mismatch on channel {} commitment={commitment}: net_payout={net_payout} expected_net={expected_net} (expected_total={expected_total}, commit_fee={commit_fee}, settlement_fees={total_settlement_fees})",
                            edge.channel
                        );
                    }
                } else {
                    let exact_fee_budget = commit_fee.saturating_add(total_settlement_fees);
                    let mut sum_net_payout: u128 = 0;
                    let mut sum_expected: u128 = 0;
                    for (side, state) in states.into_iter().enumerate() {
                        let node = endpoints[side];
                        let wallet_lock = crate::chain::SimulatedChain::wallet_lock_script(
                            fnn::fiber::Privkey::from([(node + 1) as u8; 32]),
                        );
                        let lock_hash: [u8; 32] = wallet_lock
                            .calc_script_hash()
                            .as_slice()
                            .try_into()
                            .expect("32-byte script hash");
                        let received = terminal_by_lock.get(&lock_hash).copied().unwrap_or(0);
                        let contributed = external_inputs_by_lock
                            .get(&lock_hash)
                            .copied()
                            .unwrap_or(0);
                        let Some(net_payout) = received.checked_sub(contributed) else {
                            driver
                                .coverage
                                .record_never_violation("never:balance_conservation_violation");
                            anyhow::bail!(
                                "Ledger::audit_close: node {} net on-chain payout underflowed (received={received} < contributed={contributed}) on channel {}",
                                NAMES[node],
                                edge.channel
                            );
                        };
                        let expected = self.balances[edge_index][side]
                            .saturating_add(u128::from(state.local_reserved_ckb_amount));
                        sum_net_payout = sum_net_payout.saturating_add(net_payout);
                        sum_expected = sum_expected.saturating_add(expected);
                        if net_payout > expected || expected - net_payout > exact_fee_budget {
                            driver
                                .coverage
                                .record_never_violation("never:balance_conservation_violation");
                            anyhow::bail!(
                                "Ledger::audit_close: per-endpoint payout mismatch for node {} channel {} commitment={commitment}: net_payout={net_payout} expected={expected} exact_fee_budget={exact_fee_budget}",
                                NAMES[node],
                                edge.channel
                            );
                        }
                    }
                    let expected_combined = sum_expected.saturating_sub(exact_fee_budget);
                    if sum_net_payout != expected_combined {
                        driver
                            .coverage
                            .record_never_violation("never:balance_conservation_violation");
                        anyhow::bail!(
                            "Ledger::audit_close: combined per-endpoint payout mismatch on channel {} commitment={commitment}: sum_net={sum_net_payout} expected_combined={expected_combined} (commit_fee={commit_fee}, settlement_fees={total_settlement_fees})",
                            edge.channel
                        );
                    }
                }
            } else if let Some(udt_type) = states[0].funding_udt_type_script.as_ref() {
                let decode_udt = |output: &ckb_types::packed::CellOutput, data: &[u8]| -> u128 {
                    if output.type_().to_opt().as_ref() != Some(udt_type) {
                        return 0;
                    }
                    data.get(..16)
                        .and_then(|slice| <[u8; 16]>::try_from(slice).ok())
                        .map(u128::from_le_bytes)
                        .unwrap_or(0)
                };
                let commit_udt_outputs: u128 = commit_tx
                    .outputs()
                    .into_iter()
                    .enumerate()
                    .map(|(idx, output)| {
                        let data = commit_tx
                            .outputs_data()
                            .get(idx)
                            .map(|d| d.raw_data().to_vec())
                            .unwrap_or_default();
                        decode_udt(&output, &data)
                    })
                    .sum();
                let mut external_udt_by_lock: BTreeMap<[u8; 32], u128> = BTreeMap::new();
                let mut total_external_udt = 0u128;
                for &tx_hash in &settlements {
                    let tx = driver
                        .runtime
                        .chain
                        .confirmed_transaction(tx_hash)
                        .with_context(|| {
                            format!("missing settlement tx {tx_hash} for UDT audit")
                        })?;
                    let mut tx_in_udt = 0u128;
                    for input_pt in tx.input_pts_iter() {
                        let prev_tx: Hash256 = input_pt.tx_hash().into();
                        let prev_idx: u32 = input_pt.index().unpack();
                        let prev_view = driver
                            .runtime
                            .chain
                            .confirmed_transaction(prev_tx)
                            .with_context(|| format!("missing prev tx {prev_tx} for UDT audit"))?;
                        let prev_out = prev_view
                            .outputs()
                            .get(prev_idx as usize)
                            .with_context(|| format!("missing prev output {prev_tx}:{prev_idx}"))?;
                        let prev_data = prev_view
                            .outputs_data()
                            .get(prev_idx as usize)
                            .map(|d| d.raw_data().to_vec())
                            .unwrap_or_default();
                        let amt = decode_udt(&prev_out, &prev_data);
                        tx_in_udt = tx_in_udt.saturating_add(amt);
                        if !tx_set.contains(&prev_tx) && amt > 0 {
                            let lock_hash: [u8; 32] = prev_out
                                .lock()
                                .calc_script_hash()
                                .as_slice()
                                .try_into()
                                .expect("32-byte script hash");
                            *external_udt_by_lock.entry(lock_hash).or_default() += amt;
                            total_external_udt = total_external_udt.saturating_add(amt);
                        }
                    }
                    let tx_out_udt: u128 = tx
                        .outputs()
                        .into_iter()
                        .enumerate()
                        .map(|(idx, output)| {
                            let data = tx
                                .outputs_data()
                                .get(idx)
                                .map(|d| d.raw_data().to_vec())
                                .unwrap_or_default();
                            decode_udt(&output, &data)
                        })
                        .sum();
                    if tx_out_udt != tx_in_udt {
                        driver
                            .coverage
                            .record_never_violation("never:balance_conservation_violation");
                        anyhow::bail!(
                            "Ledger::audit_close: UDT settlement tx {tx_hash} conservation violated (in={tx_in_udt} != out={tx_out_udt}) on channel {}",
                            edge.channel
                        );
                    }
                }
                let mut terminal_udt_by_lock: BTreeMap<[u8; 32], u128> = BTreeMap::new();
                let mut total_terminal_udt = 0u128;
                for &tx_hash in &tx_set {
                    let tx = driver
                        .runtime
                        .chain
                        .confirmed_transaction(tx_hash)
                        .with_context(|| format!("missing lineage tx {tx_hash} for UDT audit"))?;
                    for (idx, output) in tx.outputs().into_iter().enumerate() {
                        if consumed_internal.contains(&(tx_hash, idx as u32)) {
                            continue;
                        }
                        let data = tx
                            .outputs_data()
                            .get(idx)
                            .map(|d| d.raw_data().to_vec())
                            .unwrap_or_default();
                        let amt = decode_udt(&output, &data);
                        if amt > 0 {
                            let lock_hash: [u8; 32] = output
                                .lock()
                                .calc_script_hash()
                                .as_slice()
                                .try_into()
                                .expect("32-byte script hash");
                            *terminal_udt_by_lock.entry(lock_hash).or_default() += amt;
                            total_terminal_udt = total_terminal_udt.saturating_add(amt);
                        }
                    }
                }
                let expected_global_udt = commit_udt_outputs.saturating_add(total_external_udt);
                if total_terminal_udt != expected_global_udt {
                    driver
                        .coverage
                        .record_never_violation("never:balance_conservation_violation");
                    anyhow::bail!(
                        "Ledger::audit_close: global UDT conservation mismatch on channel {} commitment={commitment}: terminal={total_terminal_udt} != expected={expected_global_udt}",
                        edge.channel
                    );
                }
                if driver.is_shared_external_watchtower() {
                    let wallet_lock = crate::chain::SimulatedChain::wallet_lock_script(
                        fnn::fiber::Privkey::from([0x57; 32]),
                    );
                    let lock_hash: [u8; 32] = wallet_lock
                        .calc_script_hash()
                        .as_slice()
                        .try_into()
                        .expect("32-byte script hash");
                    let received = terminal_udt_by_lock.get(&lock_hash).copied().unwrap_or(0);
                    let contributed = external_udt_by_lock.get(&lock_hash).copied().unwrap_or(0);
                    let Some(net_udt) = received.checked_sub(contributed) else {
                        driver
                            .coverage
                            .record_never_violation("never:balance_conservation_violation");
                        anyhow::bail!(
                            "Ledger::audit_close: shared watchtower UDT payout underflowed (received={received} < contributed={contributed}) on channel {}",
                            edge.channel
                        );
                    };
                    let expected_total =
                        self.balances[edge_index][0].saturating_add(self.balances[edge_index][1]);
                    if net_udt != expected_total {
                        driver
                            .coverage
                            .record_never_violation("never:balance_conservation_violation");
                        anyhow::bail!(
                            "Ledger::audit_close: shared watchtower UDT payout mismatch on channel {} commitment={commitment}: net_udt={net_udt} != expected_total={expected_total}",
                            edge.channel
                        );
                    }
                    // Also verify exact CKB-reserve conservation on UDT channel closes.
                    let ckb_received = terminal_by_lock.get(&lock_hash).copied().unwrap_or(0);
                    let ckb_contributed = external_inputs_by_lock
                        .get(&lock_hash)
                        .copied()
                        .unwrap_or(0);
                    let Some(net_ckb) = ckb_received.checked_sub(ckb_contributed) else {
                        driver
                            .coverage
                            .record_never_violation("never:balance_conservation_violation");
                        anyhow::bail!(
                            "Ledger::audit_close: shared watchtower UDT CKB-reserve payout underflowed (received={ckb_received} < contributed={ckb_contributed}) on channel {}",
                            edge.channel
                        );
                    };
                    let expected_ckb_total: u128 = states
                        .iter()
                        .map(|s| u128::from(s.local_reserved_ckb_amount))
                        .sum();
                    let expected_ckb_net = expected_ckb_total
                        .saturating_sub(commit_fee.saturating_add(total_settlement_fees));
                    if net_ckb != expected_ckb_net {
                        driver
                            .coverage
                            .record_never_violation("never:balance_conservation_violation");
                        anyhow::bail!(
                            "Ledger::audit_close: shared watchtower UDT CKB-reserve mismatch on channel {} commitment={commitment}: net_ckb={net_ckb} expected_ckb_net={expected_ckb_net}",
                            edge.channel
                        );
                    }
                } else {
                    let exact_fee_budget = commit_fee.saturating_add(total_settlement_fees);
                    let mut sum_net_ckb: u128 = 0;
                    let mut sum_expected_ckb: u128 = 0;
                    for (side, &node) in endpoints.iter().enumerate() {
                        let wallet_lock = crate::chain::SimulatedChain::wallet_lock_script(
                            fnn::fiber::Privkey::from([(node + 1) as u8; 32]),
                        );
                        let lock_hash: [u8; 32] = wallet_lock
                            .calc_script_hash()
                            .as_slice()
                            .try_into()
                            .expect("32-byte script hash");
                        let received = terminal_udt_by_lock.get(&lock_hash).copied().unwrap_or(0);
                        let contributed =
                            external_udt_by_lock.get(&lock_hash).copied().unwrap_or(0);
                        let Some(net_udt) = received.checked_sub(contributed) else {
                            driver
                                .coverage
                                .record_never_violation("never:balance_conservation_violation");
                            anyhow::bail!(
                                "Ledger::audit_close: node {} UDT payout underflowed (received={received} < contributed={contributed}) on channel {}",
                                NAMES[node],
                                edge.channel
                            );
                        };
                        let expected = self.balances[edge_index][side];
                        if net_udt != expected {
                            driver
                                .coverage
                                .record_never_violation("never:balance_conservation_violation");
                            anyhow::bail!(
                                "Ledger::audit_close: per-endpoint UDT payout mismatch for node {} channel {} commitment={commitment}: net_udt={net_udt} != expected={expected}",
                                NAMES[node],
                                edge.channel
                            );
                        }
                        let ckb_received = terminal_by_lock.get(&lock_hash).copied().unwrap_or(0);
                        let ckb_contributed = external_inputs_by_lock
                            .get(&lock_hash)
                            .copied()
                            .unwrap_or(0);
                        let Some(net_ckb) = ckb_received.checked_sub(ckb_contributed) else {
                            driver
                                .coverage
                                .record_never_violation("never:balance_conservation_violation");
                            anyhow::bail!(
                                "Ledger::audit_close: node {} UDT CKB-reserve payout underflowed (received={ckb_received} < contributed={ckb_contributed}) on channel {}",
                                NAMES[node],
                                edge.channel
                            );
                        };
                        let expected_ckb = u128::from(states[side].local_reserved_ckb_amount);
                        sum_net_ckb = sum_net_ckb.saturating_add(net_ckb);
                        sum_expected_ckb = sum_expected_ckb.saturating_add(expected_ckb);
                        if net_ckb > expected_ckb || expected_ckb - net_ckb > exact_fee_budget {
                            driver
                                .coverage
                                .record_never_violation("never:balance_conservation_violation");
                            anyhow::bail!(
                                "Ledger::audit_close: per-endpoint UDT CKB-reserve mismatch for node {} channel {} commitment={commitment}: net_ckb={net_ckb} expected_ckb={expected_ckb} exact_fee_budget={exact_fee_budget}",
                                NAMES[node],
                                edge.channel
                            );
                        }
                    }
                    let expected_combined_ckb =
                        sum_expected_ckb.saturating_sub(exact_fee_budget);
                    if sum_net_ckb != expected_combined_ckb {
                        driver
                            .coverage
                            .record_never_violation("never:balance_conservation_violation");
                        anyhow::bail!(
                            "Ledger::audit_close: combined UDT CKB-reserve payout mismatch on channel {} commitment={commitment}: sum_net_ckb={sum_net_ckb} expected_combined_ckb={expected_combined_ckb}",
                            edge.channel
                        );
                    }
                }
            }
        }
        Ok(())
    }

    fn record(&mut self, peers: &[Pubkey], receipt: &TlcSettlement) -> Result<(TlcKey, usize)> {
        let intent = self
            .payments
            .get_mut(&receipt.payment)
            .with_context(|| format!("fulfillment for unissued payment: {receipt:?}"))?;
        let index = self
            .edges
            .iter()
            .position(|edge| edge.channel == receipt.channel)
            .with_context(|| format!("fulfillment on unknown channel: {receipt:?}"))?;
        let edge = &self.edges[index];
        let nodes = [edge.sender, edge.receiver];
        let side = nodes
            .iter()
            .position(|&node| peers[node] == receipt.node)
            .with_context(|| format!("fulfillment at unknown endpoint: {receipt:?}"))?;
        let key = TlcKey {
            channel: receipt.channel,
            from: nodes[if receipt.offered { side } else { 1 - side }],
            id: receipt.id,
        };
        self.tlcs_by_payment
            .entry(receipt.payment)
            .or_default()
            .insert(key);
        let fulfillment = self.tlcs.entry(key).or_default();
        let (own, peer) = if receipt.offered {
            (&mut fulfillment.offered, &fulfillment.received)
        } else {
            (&mut fulfillment.received, &fulfillment.offered)
        };
        ensure!(
            own.is_none(),
            "duplicate durable fulfillment: {key:?} {receipt:?}"
        );
        if let Some(peer) = peer {
            ensure!(
                (receipt.payment, receipt.amount) == (peer.payment, peer.amount),
                "channel endpoints disagree on fulfilled TLC {key:?}: {receipt:?} vs {peer:?}"
            );
        }
        if let Some(attempt) = receipt
            .attempt
            .filter(|_| receipt.offered && receipt.previous.is_none())
        {
            ensure!(
                intent.started_shards.insert(attempt),
                "payment {} fulfilled attempt {attempt} more than once",
                receipt.payment
            );
        }
        if !receipt.offered && nodes[side] == intent.recipient {
            intent.delivered = intent
                .delivered
                .checked_add(receipt.amount)
                .context("invoice receipts overflowed")?;
            ensure!(
                intent.delivered <= intent.amount,
                "overpaid invoice {}: delivered {}, expected {}",
                receipt.payment,
                intent.delivered,
                intent.amount
            );
        }
        let balance = &mut self.balances[index][side];
        *balance = if receipt.offered {
            balance.checked_sub(receipt.amount)
        } else {
            balance.checked_add(receipt.amount)
        }
        .with_context(|| format!("invalid balance change: {receipt:?}"))?;
        ensure!(
            *balance <= edge.before.iter().sum(),
            "channel capacity exceeded: {receipt:?}"
        );
        *own = Some(receipt.clone());
        self.fulfillment_count += 1;
        Ok((key, nodes[side]))
    }

    pub(super) fn onchain_endpoints(&self, driver: &Driver) -> BTreeSet<usize> {
        self.edges
            .iter()
            .filter(|edge| {
                !self.closed.contains_key(&edge.channel)
                    && driver
                        .runtime
                        .chain
                        .funding_spend(edge.funding_tx)
                        .is_some()
            })
            .flat_map(|edge| [edge.sender, edge.receiver])
            .collect()
    }

    pub(super) fn onchain_channels(&self, driver: &Driver) -> Vec<Hash256> {
        self.edges
            .iter()
            .filter(|edge| {
                !self.closed.contains_key(&edge.channel)
                    && driver
                        .runtime
                        .chain
                        .funding_spend(edge.funding_tx)
                        .is_some_and(|spend| !driver.runtime.chain.commitment_settled(spend))
            })
            .map(|edge| edge.channel)
            .collect()
    }

    pub(super) fn next_onchain_expiry(&self, driver: &Driver) -> Option<u64> {
        let now = driver.clock_ms();
        self.edges
            .iter()
            .flat_map(|edge| [edge.sender, edge.receiver].map(|node| (edge, node)))
            .filter_map(|(edge, node)| {
                let state = driver.runtime.channel(node, &edge.channel)?;
                let funding = state.get_funding_transaction_outpoint()?;
                let commitment = Hash256::from(state.shutdown_transaction_hash.clone()?);
                if !state.is_waiting_onchain_settlement()
                    || driver.runtime.chain.confirmed_spend(&funding) != Some(commitment)
                    || driver.runtime.chain.commitment_settled(commitment)
                {
                    return None;
                }
                let store = driver.runtime.store(node).ok()?;
                let record = store.get_shutdown_settlement_record(&edge.channel)?;
                if Hash256::from(record.shutdown_tx_hash) != commitment {
                    return None;
                }
                record
                    .settlement_data
                    .tlcs
                    .iter()
                    .filter_map(|tlc| {
                        let id = if record.for_remote {
                            tlc.tlc_id
                        } else {
                            tlc.tlc_id.flip()
                        };
                        (tlc.expiry > now
                            && store
                                .get_onchain_tlc_settlement(&edge.channel, id, &tlc.payment_hash)
                                .is_none())
                        .then_some(tlc.expiry)
                    })
                    .min()
            })
            .min()
    }

    fn closed_coop_tx(
        driver: &Driver,
        edge: &Edge,
        a: &ChannelActorState,
        b: &ChannelActorState,
    ) -> Option<Hash256> {
        let (ChannelState::Closed(a_flags), ChannelState::Closed(b_flags)) = (a.state, b.state)
        else {
            return None;
        };
        if !a_flags.contains(CloseFlags::COOPERATIVE)
            || !b_flags.contains(CloseFlags::COOPERATIVE)
            || a.any_tlc_pending()
            || b.any_tlc_pending()
        {
            return None;
        }
        let close_tx = driver.runtime.chain.funding_spend(edge.funding_tx)?;
        let a_hash = a.shutdown_transaction_hash.clone().map(Hash256::from)?;
        let b_hash = b.shutdown_transaction_hash.clone().map(Hash256::from)?;
        (a_hash == close_tx && b_hash == close_tx).then_some(close_tx)
    }

    fn audit_coop_close(
        &self,
        driver: &Driver,
        edge_index: usize,
        edge: &Edge,
        close_tx_hash: Hash256,
        states: [&ChannelActorState; 2],
    ) -> Result<()> {
        use ckb_types::prelude::Unpack;
        let close_tx = driver
            .runtime
            .chain
            .confirmed_transaction(close_tx_hash)
            .with_context(|| {
                format!(
                    "Ledger::audit_coop_close: missing confirmed coop-close tx {close_tx_hash} for channel {}",
                    edge.channel
                )
            })?;
        let funding_cap = states[0]
            .get_funding_transaction_outpoint()
            .and_then(|op| driver.runtime.chain.cell_output(&op))
            .map(|out| u128::from(Unpack::<u64>::unpack(&out.capacity())))
            .with_context(|| {
                format!(
                    "Ledger::audit_coop_close: missing funding cell for channel {}",
                    edge.channel
                )
            })?;
        let close_scripts = [
            states[0]
                .local_shutdown_info
                .as_ref()
                .map(|i| i.close_script.clone())
                .unwrap_or_else(|| states[0].get_local_shutdown_script()),
            states[1]
                .local_shutdown_info
                .as_ref()
                .map(|i| i.close_script.clone())
                .unwrap_or_else(|| states[1].get_local_shutdown_script()),
        ];
        ensure!(
            states[0].funding_udt_type_script == states[1].funding_udt_type_script,
            "Ledger::audit_coop_close: endpoints disagree on funding_udt_type_script for channel {}",
            edge.channel
        );
        ensure!(
            close_tx.inputs().len() == 1,
            "Ledger::audit_coop_close: channel {} coop close tx {close_tx_hash} has {} inputs (expected 1)",
            edge.channel,
            close_tx.inputs().len()
        );
        let udt_type = states[0].funding_udt_type_script.as_ref();
        let is_udt = udt_type.is_some();
        let mut out_ckb = [0u128; 2];
        let mut out_udt = [0u128; 2];
        let mut close_out_cap: u128 = 0;
        let mut close_out_udt: u128 = 0;
        for (idx, output) in close_tx.outputs().into_iter().enumerate() {
            let cap = u128::from(Unpack::<u64>::unpack(&output.capacity()));
            let lock = output.lock();
            close_out_cap = close_out_cap.saturating_add(cap);
            let udt_amt = if let Some(expected_udt) = udt_type {
                if output.type_().to_opt().as_ref() == Some(expected_udt) {
                    close_tx
                        .outputs_data()
                        .get(idx)
                        .and_then(|d| {
                            let raw = d.raw_data();
                            (raw.len() >= 16)
                                .then(|| u128::from_le_bytes(raw[..16].try_into().unwrap()))
                        })
                        .unwrap_or(0)
                } else {
                    0
                }
            } else {
                0
            };
            close_out_udt = close_out_udt.saturating_add(udt_amt);
            if lock == close_scripts[0] {
                out_ckb[0] = out_ckb[0].saturating_add(cap);
                out_udt[0] = out_udt[0].saturating_add(udt_amt);
            } else if lock == close_scripts[1] {
                out_ckb[1] = out_ckb[1].saturating_add(cap);
                out_udt[1] = out_udt[1].saturating_add(udt_amt);
            } else {
                anyhow::bail!(
                    "Ledger::audit_coop_close: channel {} coop close output {idx} pays unauthorized lock",
                    edge.channel
                );
            }
        }
        if close_out_cap > funding_cap {
            driver
                .coverage
                .record_never_violation("never:balance_conservation_violation");
            bail!(
                "Ledger::audit_coop_close: channel {} coop close inflated CKB ({close_out_cap} > {funding_cap})",
                edge.channel
            );
        }
        let close_fee = funding_cap - close_out_cap;
        const MAX_COOP_CLOSE_FEE: u128 = 2_000_000;
        if close_fee > MAX_COOP_CLOSE_FEE {
            driver
                .coverage
                .record_never_violation("never:balance_conservation_violation");
            bail!(
                "Ledger::audit_coop_close: channel {} coop close fee {close_fee} exceeds cap {MAX_COOP_CLOSE_FEE}",
                edge.channel
            );
        }
        let distinct_scripts = close_scripts[0] != close_scripts[1];
        if is_udt {
            let expected_ckb = [
                u128::from(states[0].local_reserved_ckb_amount),
                u128::from(states[1].local_reserved_ckb_amount),
            ];
            let expected_udt = self.balances[edge_index];
            ensure!(
                expected_ckb[0].saturating_add(expected_ckb[1]) == funding_cap,
                "Ledger::audit_coop_close: UDT channel {} reserved CKB sum != funding_cap ({funding_cap})",
                edge.channel
            );
            ensure!(
                close_out_udt == expected_udt[0].saturating_add(expected_udt[1]),
                "Ledger::audit_coop_close: UDT channel {} total UDT mismatch ({close_out_udt} != {})",
                edge.channel,
                expected_udt[0].saturating_add(expected_udt[1])
            );
            if distinct_scripts {
                for side in 0..2 {
                    ensure!(
                        out_udt[side] == expected_udt[side],
                        "Ledger::audit_coop_close: UDT channel {} side {side} UDT payout {} != expected {}",
                        edge.channel,
                        out_udt[side],
                        expected_udt[side]
                    );
                    ensure!(
                        out_ckb[side] <= expected_ckb[side]
                            && expected_ckb[side] - out_ckb[side] <= close_fee,
                        "Ledger::audit_coop_close: UDT channel {} side {side} CKB payout {} outside [expected-fee, expected] ({}, fee={close_fee})",
                        edge.channel,
                        out_ckb[side],
                        expected_ckb[side]
                    );
                }
            }
        } else {
            let expected = [
                self.balances[edge_index][0]
                    .saturating_add(u128::from(states[0].local_reserved_ckb_amount)),
                self.balances[edge_index][1]
                    .saturating_add(u128::from(states[1].local_reserved_ckb_amount)),
            ];
            ensure!(
                expected[0].saturating_add(expected[1]) == funding_cap,
                "Ledger::audit_coop_close: CKB channel {} ledger expected total {} != funding_cap {funding_cap}",
                edge.channel,
                expected[0].saturating_add(expected[1])
            );
            if distinct_scripts {
                for side in 0..2 {
                    ensure!(
                        out_ckb[side] <= expected[side]
                            && expected[side] - out_ckb[side] <= close_fee,
                        "Ledger::audit_coop_close: CKB channel {} side {side} payout {} outside [expected-fee, expected] ({}, fee={close_fee})",
                        edge.channel,
                        out_ckb[side],
                        expected[side]
                    );
                }
            }
        }
        Ok(())
    }

    fn closed_commitment(
        driver: &Driver,
        edge: &Edge,
        a: &ChannelActorState,
        b: &ChannelActorState,
    ) -> Option<Hash256> {
        let (ChannelState::Closed(a_flags), ChannelState::Closed(b_flags)) = (a.state, b.state)
        else {
            return None;
        };
        if a.is_waiting_onchain_settlement()
            || b.is_waiting_onchain_settlement()
            || !((a_flags.contains(CloseFlags::UNCOOPERATIVE_LOCAL)
                && b_flags.contains(CloseFlags::UNCOOPERATIVE_REMOTE))
                || (a_flags.contains(CloseFlags::UNCOOPERATIVE_REMOTE)
                    && b_flags.contains(CloseFlags::UNCOOPERATIVE_LOCAL)))
            || a.shutdown_transaction_hash != b.shutdown_transaction_hash
        {
            return None;
        }
        let funding = a.get_funding_transaction_outpoint()?;
        let commitment = Hash256::from(a.shutdown_transaction_hash.clone()?);
        (b.get_funding_transaction_outpoint().as_ref() == Some(&funding)
            && driver.runtime.chain.funding_spend(edge.funding_tx) == Some(commitment)
            && driver.runtime.chain.commitment_settled(commitment))
        .then_some(commitment)
    }

    pub(super) fn channels_drained(&self, driver: &Driver) -> bool {
        self.edges.iter().all(|edge| {
            let a = driver.runtime.channel(edge.sender, &edge.channel);
            let b = driver.runtime.channel(edge.receiver, &edge.channel);
            let Some((a, b)) = a.zip(b) else {
                return false;
            };
            if a.is_closed() || b.is_closed() {
                return self.close_still_canonical(driver, edge);
            }
            driver.runtime.link(edge.sender, edge.receiver)
                && [a, b].into_iter().all(|state| {
                    state.state == ChannelState::ChannelReady
                        && state.connectivity_state == ChannelConnectivityState::Online
                        && !state.tlc_state.waiting_ack
                        // Applied failures are retained until the next commitment.
                        && state.tlc_state.all_tlcs().all(|tlc| {
                            tlc.is_fail_remove_confirmed()
                                && tlc.removed_confirmed_at.is_some()
                                && tlc.applied_flags.contains(AppliedFlags::REMOVE)
                        })
                })
        })
    }

    pub(super) fn channel_diagnostics(&self, driver: &Driver) -> Vec<String> {
        self.edges
            .iter()
            .flat_map(|edge| {
                [edge.sender, edge.receiver].map(|node| {
                    let state = driver.runtime.channel(node, &edge.channel);
                    let summary = state.as_ref().map(|state| {
                        let tlcs = state
                            .tlc_state
                            .all_tlcs()
                            .map(|tlc| {
                                (
                                    tlc.payment_hash,
                                    tlc.tlc_id,
                                    &tlc.status,
                                    &tlc.applied_flags,
                                )
                            })
                            .collect::<Vec<_>>();
                        (
                            state.state,
                            state.connectivity_state,
                            state.tlc_state.waiting_ack,
                            tlcs,
                        )
                    });
                    let close = state
                        .as_ref()
                        .zip(driver.runtime.store(node).ok())
                        .and_then(|(state, store)| {
                            let commitment = Hash256::from(state.shutdown_transaction_hash.clone()?);
                            let snapshot = store.get_shutdown_settlement_record(&edge.channel).map(|record| {
                                let tlcs = record.settlement_data.tlcs.into_iter()
                                    .map(|tlc| (tlc.tlc_id, tlc.payment_hash, tlc.expiry))
                                    .collect::<Vec<_>>();
                                (record.commitment_number, record.for_remote, tlcs)
                            });
                            let receipts: Vec<_> = state
                                .tlc_state
                                .all_tlcs()
                                .map(|tlc| {
                                    let receipt = store
                                        .get_onchain_tlc_settlement(
                                            &edge.channel,
                                            tlc.tlc_id,
                                            &tlc.payment_hash,
                                        )
                                        .map(|receipt| (receipt.tx_hash, receipt.preimage.is_some()));
                                    (tlc.tlc_id, tlc.expiry, receipt)
                                })
                                .collect();
                            Some(format!(
                                " commitment={commitment} chain_settled={} snapshot={snapshot:?} receipts={receipts:?}",
                                driver.runtime.chain.commitment_settled(commitment)
                            ))
                        })
                        .unwrap_or_default();
                    format!("{} {} {summary:?}{close}", NAMES[node], edge.channel)
                })
            })
            .collect()
    }

    pub(super) fn check_payments(
        &mut self,
        driver: &Driver,
        payments: &[Payment],
        must_succeed: bool,
    ) -> Result<usize> {
        let node_count = driver.runtime.peers.len();
        let mut stores: Vec<Option<fnn::store::Store>> = Vec::with_capacity(node_count);
        let mut all_channels: Vec<Vec<ChannelActorState>> = Vec::with_capacity(node_count);
        for node in 0..node_count {
            if driver.runtime.node_available(node) {
                let store = driver.runtime.store(node)?;
                let chs = store.get_all_channel_states();
                stores.push(Some(store));
                all_channels.push(chs);
            } else {
                stores.push(None);
                all_channels.push(Vec::new());
            }
        }
        let cached_stores: Vec<Option<CachedChannelStore<'_, fnn::store::Store>>> = stores
            .iter()
            .zip(all_channels.iter())
            .map(|(st, chs)| {
                st.as_ref()
                    .map(|s| CachedChannelStore::from_preloaded(s, chs))
            })
            .collect();

        let mut succeeded = 0;
        for payment in payments {
            let success = self
                .check_payment(driver, payment, must_succeed, &stores, &cached_stores)
                .with_context(|| {
                    format!(
                        "payment {} {:?} {}->{} amount={}",
                        payment.hash,
                        payment.order.kind,
                        NAMES[payment.order.from],
                        NAMES[payment.order.to],
                        payment.order.amount
                    )
                })?;
            succeeded += usize::from(success);
        }
        for edge in &self.edges {
            let a = driver
                .runtime
                .channel(edge.sender, &edge.channel)
                .context("missing channel sender")?;
            let b = driver
                .runtime
                .channel(edge.receiver, &edge.channel)
                .context("missing channel receiver")?;
            if self.close_still_canonical(driver, edge) {
                continue;
            }
            let a_round = a.get_current_commitment_numbers();
            let b_round = b.get_current_commitment_numbers();
            ensure!(
                a.get_local_balance() == b.get_remote_balance()
                    && a.get_remote_balance() == b.get_local_balance()
                    && a_round.local == b_round.remote
                    && a_round.remote == b_round.local
                    && a.tlc_state.offered_tlcs.next_tlc_id
                        == b.tlc_state.received_tlcs.next_tlc_id
                    && a.tlc_state.received_tlcs.next_tlc_id
                        == b.tlc_state.offered_tlcs.next_tlc_id,
                "channel {} endpoints did not converge",
                edge.channel
            );
        }
        for (node, &name) in NAMES.iter().enumerate().take(node_count) {
            if let Some(store) = stores[node].as_ref() {
                simulation::verify_payment_hash_index(store)
                    .map_err(|error| anyhow::anyhow!("{name} payment-hash index: {error}"))?;
                crate::oracle::audit_invoice_settlement_integrity(
                    store,
                    Some(driver.runtime.peers[node]),
                    &all_channels[node],
                    name,
                )?;
            }
        }
        for (&hash, intent) in &self.payments {
            let Some(store) = stores[intent.recipient].as_ref() else {
                continue;
            };
            let inv_status = store.get_invoice_status(&hash);
            if inv_status == Some(CkbInvoiceStatus::Paid) {
                if intent.delivered != intent.amount {
                    driver
                        .coverage
                        .record_never_violation("never:balance_conservation_violation");
                    bail!(
                        "payment atomicity violation for Paid invoice {hash}: delivered {} != required {}",
                        intent.delivered,
                        intent.amount
                    );
                }
            } else if intent.delivered != 0 {
                driver
                    .coverage
                    .record_never_violation("never:balance_conservation_violation");
                bail!(
                    "payment atomicity violation for non-Paid invoice {hash} ({inv_status:?}): partial payout delivered {} (expected 0)",
                    intent.delivered
                );
            }
        }
        Ok(succeeded)
    }

    fn check_payment(
        &mut self,
        driver: &Driver,
        payment: &Payment,
        must_succeed: bool,
        stores: &[Option<fnn::store::Store>],
        cached_stores: &[Option<CachedChannelStore<'_, fnn::store::Store>>],
    ) -> Result<bool> {
        let session = stores[payment.order.from]
            .as_ref()
            .and_then(|s| s.get_payment_session(payment.hash))
            .or_else(|| driver.swarm_session(payment));
        let status = match (session.as_ref(), cached_stores[payment.order.from].as_ref()) {
            (Some(session), Some(cached)) => Some(session.effective_status(cached)),
            (Some(session), None) => Some(driver.swarm_status(payment, session)?),
            (None, _) => None,
        };
        ensure!(
            status.is_none_or(|status| status.is_final()),
            "payment is still pending"
        );
        ensure!(
            status.is_some() || !matches!(payment.admission, Admission::Accepted),
            "admitted payment vanished"
        );
        let success = status == Some(PaymentStatus::Success);
        ensure!(
            !must_succeed || success,
            "healthy payment failed: {session:?}"
        );

        let nodes = driver.runtime.nodes.borrow();
        let payee = &nodes[payment.order.to]
            .node
            .as_ref()
            .context("payee offline")?
            .store;
        let invoice = payee
            .get_invoice_status(&payment.hash)
            .context("invoice missing")?;
        ensure!(
            invoice != CkbInvoiceStatus::Received,
            "invoice is still settling"
        );
        if matches!(
            payment.order.hold,
            Some(HoldPlan {
                action: HoldAction::Expire,
                ..
            })
        ) {
            ensure!(
                !success,
                "HoldAction::Expire manual hold invoice unexpectedly settled"
            );
            ensure!(
                matches!(invoice, CkbInvoiceStatus::Open | CkbInvoiceStatus::Expired),
                "HoldAction::Expire manual hold invoice converged to unexpected status {invoice:?}"
            );
        }
        ensure!(
            (invoice == CkbInvoiceStatus::Paid) == success,
            "payer and payee disagree: payment={status:?} invoice={invoice:?}"
        );
        ensure!(
            payee.get_payment_hold_tlcs(payment.hash).is_empty(),
            "invoice still holds TLCs"
        );
        let mut ids = BTreeSet::new();
        let mut paths = BTreeSet::new();
        let mut amount = 0;
        let mut fee = 0;
        let attempts = session
            .as_ref()
            .map_or(0, |session| session.attempts_count());
        if let Some(session) = session {
            ensure!(
                session.last_error_code != Some(TlcErrorCode::InvalidOnionError)
                    && !session
                        .last_error
                        .as_deref()
                        .is_some_and(|err| err.contains("InvalidOnionError")),
                "honest payment decoded InvalidOnionError: code={:?}, last_error={:?}",
                session.last_error_code,
                session.last_error
            );
            for attempt in session.attempts() {
                ensure!(
                    !attempt
                        .last_error
                        .as_deref()
                        .is_some_and(|err| err.contains("InvalidOnionError")),
                    "honest payment attempt {} decoded InvalidOnionError: {:?}",
                    attempt.id,
                    attempt.last_error
                );
            }
            for attempt in session.attempts().filter(|attempt| attempt.is_success()) {
                ensure!(success, "failed payment has a successful attempt");
                ensure!(
                    ids.insert(attempt.id),
                    "duplicate successful attempt {}",
                    attempt.id
                );
                let (delivered, route_fee) = self.check_attempt(driver, payment, attempt)?;
                amount += delivered;
                fee += route_fee;
                paths.insert(Hash256::from(
                    attempt.route.nodes[0].channel_outpoint.tx_hash(),
                ));
            }
        }
        let delivered_intent = self
            .payments
            .get(&payment.hash)
            .map(|intent| intent.delivered)
            .unwrap_or(0);
        if success {
            ensure!(
                amount == payment.order.amount,
                "received {amount}, expected {}",
                payment.order.amount
            );
            ensure!(
                delivered_intent == payment.order.amount,
                "durable payee settlements delivered {delivered_intent}, expected {}",
                payment.order.amount
            );
            let max_parts = if payment.order.kind == Kind::Mpp {
                2 + usize::from(payment.hash.as_ref()[0] % 3)
            } else {
                1
            };
            ensure!(
                match payment.order.kind {
                    Kind::Mpp if must_succeed => (2..=max_parts).contains(&ids.len()),
                    Kind::Mpp => (1..=max_parts).contains(&ids.len()),
                    _ => ids.len() == 1,
                },
                "unexpected number of successful shards: {} (max_parts={max_parts})",
                ids.len()
            );
            if must_succeed && payment.order.kind == Kind::Mpp {
                ensure!(paths.len() >= 2, "healthy MPP did not use multiple paths");
            }
        } else {
            ensure!(
                amount == 0 && ids.is_empty() && delivered_intent == 0,
                "failed/unpaid payment retained non-zero settled value: amount={amount} shards={} delivered={delivered_intent}",
                ids.len()
            );
        }
        if let Some(keys) = self.tlcs_by_payment.get(&payment.hash) {
            for key in keys {
                ensure!(
                    self.consumed.contains(key),
                    "fulfilled TLC {key:?} has no successful attempt"
                );
            }
        }
        driver.runtime.note(format_args!(
            "swarm audit {:?} {}->{} hash={} status={status:?} shards={} delivered={amount} fee={fee} attempts={attempts}",
            payment.order.kind, NAMES[payment.order.from], NAMES[payment.order.to], payment.hash, ids.len()
        ));
        Ok(success)
    }

    fn check_attempt(
        &mut self,
        driver: &Driver,
        payment: &Payment,
        attempt: &Attempt,
    ) -> Result<(u128, u128)> {
        let route = &attempt.route.nodes;
        ensure!(
            route.len() >= 2
                && route
                    .first()
                    .is_some_and(|hop| hop.pubkey == driver.runtime.peers[payment.order.from])
                && route
                    .last()
                    .is_some_and(|hop| hop.pubkey == driver.runtime.peers[payment.order.to]),
            "wrong route endpoints: {route:?}"
        );
        ensure!(
            payment.order.kind == Kind::Direct || route.len() >= 3,
            "multihop payment did not use a relay"
        );
        let mut previous: Option<(TlcKey, u128)> = None;
        for pair in route.windows(2) {
            let [from, to] = pair else { unreachable!() };
            let edge = self
                .edges
                .iter()
                .find(|edge| Hash256::from(from.channel_outpoint.tx_hash()) == edge.funding_tx)
                .context("route uses unknown funding outpoint")?;
            let sender = if driver.runtime.peers[edge.sender] == from.pubkey
                && driver.runtime.peers[edge.receiver] == to.pubkey
            {
                edge.sender
            } else {
                ensure!(
                    driver.runtime.peers[edge.receiver] == from.pubkey
                        && driver.runtime.peers[edge.sender] == to.pubkey,
                    "route uses channel {} with wrong endpoints",
                    edge.channel
                );
                edge.receiver
            };
            let mut matches = self
                .tlcs_by_payment
                .get(&payment.hash)
                .into_iter()
                .flat_map(|keys| keys.iter())
                .filter_map(|key| {
                    if key.channel != edge.channel || key.from != sender {
                        return None;
                    }
                    let tlc = self.tlcs.get(key)?;
                    let matched = tlc.offered.as_ref().is_some_and(|receipt| {
                        receipt.payment == payment.hash
                            && match previous {
                                Some((upstream, _)) => {
                                    receipt.previous == Some((upstream.channel, upstream.id))
                                }
                                None => {
                                    receipt.attempt == Some(attempt.id)
                                        && receipt.previous.is_none()
                                }
                            }
                    });
                    matched.then_some((key, tlc))
                });
            let (&key, tlc) = matches.next().with_context(|| {
                format!(
                    "no fulfilled TLC for attempt {} on {} from {} after {previous:?}",
                    attempt.id, edge.channel, NAMES[sender]
                )
            })?;
            ensure!(
                matches.next().is_none(),
                "multiple fulfilled TLCs for one attempt hop on {}",
                edge.channel
            );
            let sent = tlc.offered.as_ref().expect("matched offered receipt");
            ensure!(
                tlc.received.is_some(),
                "recipient did not durably apply TLC {key:?}"
            );
            ensure!(
                sent.amount == from.amount && sent.amount > 0,
                "wrong amount for TLC {key:?}: {sent:?}"
            );
            if let Some((_, incoming)) = previous {
                let base_fee_ppm = if sender == edge.sender { edge.fee } else { 0 };
                let base_fee = (sent.amount * base_fee_ppm).div_ceil(1_000_000);
                let mutated_fee =
                    (sent.amount * super::MUTATED_RELAY_FEE_PPM).div_ceil(1_000_000);
                ensure!(
                    incoming == sent.amount + base_fee || incoming == sent.amount + mutated_fee,
                    "wrong relay fee for TLC {key:?}: {incoming} -> {} expected fee {base_fee} or {mutated_fee}",
                    sent.amount
                );
            }
            ensure!(
                self.consumed.insert(key),
                "TLC {key:?} credited to more than one shard"
            );
            previous = Some((key, sent.amount));
        }
        let delivered = previous.context("empty payment route")?.1;
        ensure!(
            delivered == attempt.route.receiver_amount(),
            "last hop disagrees with receiver amount"
        );
        Ok((delivered, route[0].amount - delivered))
    }

    pub(super) fn check_consumed(&self) -> Result<()> {
        ensure!(
            self.tlcs.len() == self.consumed.len(),
            "unaccounted durable fulfillments remain"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use fnn::fiber::{Hash256, Privkey};
    use fnn::simulation::TlcSettlement;

    use super::{Edge, Ledger};

    #[test]
    fn rejects_replayed_fulfillments_and_overpaid_invoices() {
        let payment = Hash256::from([1; 32]);
        let channel = Hash256::from([2; 32]);
        let peers = [
            Privkey::from([1; 32]).pubkey(),
            Privkey::from([2; 32]).pubkey(),
        ];
        let edges = [Edge {
            sender: 0,
            receiver: 1,
            channel,
            before: [1000; 2],
            funding_tx: Hash256::default(),
            fee: 0,
        }];
        let mut ledger = Ledger::new(&edges);
        ledger.register(payment, 0, 1, 100).unwrap();
        let mut receipt = TlcSettlement {
            node: peers[0],
            channel,
            id: 0,
            offered: true,
            payment,
            amount: 100,
            attempt: Some(1),
            previous: None,
        };
        ledger.record(&peers, &receipt).unwrap();
        assert!(ledger
            .record(&peers, &receipt)
            .unwrap_err()
            .to_string()
            .contains("duplicate durable fulfillment"));

        receipt.id = 1;
        assert!(ledger
            .record(&peers, &receipt)
            .unwrap_err()
            .to_string()
            .contains("fulfilled attempt 1 more than once"));

        receipt.node = peers[1];
        receipt.offered = false;
        receipt.attempt = None;
        receipt.id = 0;
        receipt.amount = 99;
        assert!(ledger
            .record(&peers, &receipt)
            .unwrap_err()
            .to_string()
            .contains("channel endpoints disagree"));
        receipt.amount = 100;
        ledger.record(&peers, &receipt).unwrap();
        receipt.id = 1;
        assert!(ledger
            .record(&peers, &receipt)
            .unwrap_err()
            .to_string()
            .contains("overpaid invoice"));
    }
}
