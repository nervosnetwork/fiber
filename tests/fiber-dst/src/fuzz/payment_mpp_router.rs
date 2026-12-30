//! Pure in-memory deterministic subsystem fuzzer for Fiber `NetworkGraph` routing,
//! MPP multi-part splitting, payment session retry, expiry boundary enforcement, and
//! side-effect-free `dry_run` execution.
//!
//! Directly drives production `fnn` routing & payment types in memory (zero SQLite,
//! zero Tokio, zero disk I/O):
//! - `fnn::fiber::graph::{NetworkGraph, NetworkGraphStateStore, GraphChannelStat, SendPaymentState}`
//! - `fnn::fiber::gossip::GossipMessageStore`
//! - `fnn::fiber::payment::{SendPaymentDataBuilder, PaymentSessionExt}`
//! - `fnn::fiber::{PaymentSession, Attempt, ChannelAnnouncement, ChannelUpdate, NodeAnnouncement}`

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use anyhow::{bail, Result};
use ckb_types::packed::OutPoint;
use ckb_types::prelude::*;
use fnn::fiber::channel::{ChannelActorState, ChannelActorStateStore};
use fnn::fiber::config::{MAX_PAYMENT_TLC_EXPIRY_LIMIT, MIN_TLC_EXPIRY_DELTA};
use fnn::fiber::gossip::GossipMessageStore;
use fnn::fiber::graph::{GraphChannelStat, NetworkGraph, NetworkGraphStateStore, SendPaymentState};
use fnn::fiber::history::{Direction, TimedResult};
use fnn::fiber::network::get_chain_hash;
use fnn::fiber::onchain_tlc_reconcile::OnChainTlcSettlement;
use fnn::fiber::payment::{PaymentSessionExt, SendPaymentDataBuilder};
use fnn::fiber::types::{BroadcastMessageWithTimestamp, HoldTlc};
use fnn::fiber::{
    AnnouncedNodeName, Attempt, BroadcastMessageID, ChannelAnnouncement, ChannelState,
    ChannelUpdate, ChannelUpdateChannelFlags, ChannelUpdateMessageFlags, Cursor, FeatureVector,
    Hash256, NodeAnnouncement, PaymentCustomRecords, PaymentHopData, PaymentSession,
    PaymentSessionKey, PaymentStatus, Privkey, Pubkey, SendPaymentData, ShutdownSettlementRecord,
    TLCId, TrampolineContext, UdtCfgInfos,
};
use fnn::fiber_types::collections::{HashMap as FiberHashMap, HashSet as FiberHashSet};

use crate::fuzz::{hash_fuzz_state, DeterministicFuzzer, FuzzReport};
use crate::prng::{Ratio, SimPrng};

#[cfg(test)]
mod tests;

/// Maximum hops allowed in a Fiber payment route.
const MAX_ROUTE_HOPS: usize = 20;

thread_local! {
    static ROUTER_VIRTUAL_CLOCK_MS: Cell<u64> = const { Cell::new(1_700_000_000_000) };
}

fn read_router_clock() -> Option<u64> {
    Some(ROUTER_VIRTUAL_CLOCK_MS.with(Cell::get))
}

/// Pure in-memory deterministic store implementing both `GossipMessageStore` and
/// `NetworkGraphStateStore` with `BTreeMap` backing (zero disk I/O, zero SQLite).
#[derive(Clone, Default)]
pub(crate) struct InMemoryGraphStore {
    inner: Arc<Mutex<InMemoryGraphStoreState>>,
}

#[derive(Default)]
struct InMemoryGraphStoreState {
    messages: BTreeMap<Cursor, BroadcastMessageWithTimestamp>,
    channel_ann_ts: BTreeMap<OutPoint, u64>,
    channel_upd_ts: BTreeMap<(OutPoint, bool), u64>,
    node_ann_ts: BTreeMap<Pubkey, u64>,
    sessions: BTreeMap<PaymentSessionKey, PaymentSession>,
    attempts: BTreeMap<(PaymentSessionKey, u64), Attempt>,
    history: BTreeMap<(OutPoint, Direction), TimedResult>,
}

/// Deterministic structural snapshot of store + graph state used to verify `dry_run`
/// side-effect freedom.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DryRunSnapshot {
    pub(crate) session_count: usize,
    pub(crate) attempt_count: usize,
    pub(crate) history_count: usize,
    pub(crate) message_count: usize,
    pub(crate) channel_count: usize,
    pub(crate) node_count: usize,
    pub(crate) latest_cursor: Cursor,
    pub(crate) channel_capacities: Vec<(OutPoint, u128)>,
    pub(crate) history_digest: String,
}

impl InMemoryGraphStore {
    fn snapshot(&self, graph: &NetworkGraph<Self>) -> DryRunSnapshot {
        let state = self.inner.lock().expect("lock in-memory graph store");
        let mut hist_bytes = Vec::new();
        for ((op, dir), tr) in &state.history {
            hist_bytes.extend_from_slice(op.as_slice());
            hist_bytes.push(match dir {
                Direction::Forward => 1,
                Direction::Backward => 2,
            });
            hist_bytes.extend_from_slice(&tr.fail_amount.to_le_bytes());
            hist_bytes.extend_from_slice(&tr.fail_time.to_le_bytes());
            hist_bytes.extend_from_slice(&tr.success_amount.to_le_bytes());
            hist_bytes.extend_from_slice(&tr.success_time.to_le_bytes());
        }
        let mut caps: Vec<(OutPoint, u128)> = graph
            .channels()
            .map(|c| (c.out_point().clone(), c.capacity()))
            .collect();
        caps.sort_by(|a, b| a.0.as_slice().cmp(b.0.as_slice()));
        DryRunSnapshot {
            session_count: state.sessions.len(),
            attempt_count: state.attempts.len(),
            history_count: state.history.len(),
            message_count: state.messages.len(),
            channel_count: graph.channels().count(),
            node_count: graph.nodes().count(),
            latest_cursor: graph.get_latest_cursor().clone(),
            channel_capacities: caps,
            history_digest: hash_fuzz_state("router_history", &hist_bytes),
        }
    }
}

impl GossipMessageStore for InMemoryGraphStore {
    fn get_broadcast_messages(
        &self,
        after_cursor: &Cursor,
        limit: usize,
    ) -> Vec<BroadcastMessageWithTimestamp> {
        let state = self.inner.lock().expect("lock store");
        let iter = state
            .messages
            .range((
                std::ops::Bound::Excluded(after_cursor.clone()),
                std::ops::Bound::Unbounded,
            ))
            .map(|(_, msg)| msg.clone());
        if limit == 0 {
            iter.collect()
        } else {
            iter.take(limit).collect()
        }
    }

    fn get_broadcast_messages_reverse(
        &self,
        before_cursor: Option<&Cursor>,
        limit: usize,
    ) -> Vec<BroadcastMessageWithTimestamp> {
        let state = self.inner.lock().expect("lock store");
        let iter = match before_cursor {
            Some(c) => state
                .messages
                .range((
                    std::ops::Bound::Unbounded,
                    std::ops::Bound::Excluded(c.clone()),
                ))
                .rev()
                .map(|(_, msg)| msg.clone())
                .collect::<Vec<_>>(),
            None => state.messages.values().rev().cloned().collect::<Vec<_>>(),
        };
        if limit == 0 {
            iter
        } else {
            iter.into_iter().take(limit).collect()
        }
    }

    fn get_broadcast_message_with_cursor(
        &self,
        cursor: &Cursor,
    ) -> Option<BroadcastMessageWithTimestamp> {
        let state = self.inner.lock().expect("lock store");
        state.messages.get(cursor).cloned()
    }

    fn get_latest_broadcast_message_cursor(&self) -> Option<Cursor> {
        let state = self.inner.lock().expect("lock store");
        state.messages.keys().next_back().cloned()
    }

    fn get_latest_channel_announcement_timestamp(&self, outpoint: &OutPoint) -> Option<u64> {
        let state = self.inner.lock().expect("lock store");
        state.channel_ann_ts.get(outpoint).copied()
    }

    fn get_latest_channel_update_timestamp(
        &self,
        outpoint: &OutPoint,
        is_node1: bool,
    ) -> Option<u64> {
        let state = self.inner.lock().expect("lock store");
        state
            .channel_upd_ts
            .get(&(outpoint.clone(), is_node1))
            .copied()
    }

    fn get_latest_node_announcement_timestamp(&self, pk: &Pubkey) -> Option<u64> {
        let state = self.inner.lock().expect("lock store");
        state.node_ann_ts.get(pk).copied()
    }

    fn delete_broadcast_message(&self, cursor: &Cursor) {
        let mut state = self.inner.lock().expect("lock store");
        state.messages.remove(cursor);
    }

    fn save_channel_announcement(&self, timestamp: u64, channel_announcement: ChannelAnnouncement) {
        let mut state = self.inner.lock().expect("lock store");
        let op = channel_announcement.channel_outpoint.clone();
        let cursor = Cursor::new(
            timestamp,
            BroadcastMessageID::ChannelAnnouncement(op.clone()),
        );
        state.channel_ann_ts.insert(op, timestamp);
        state.messages.insert(
            cursor,
            BroadcastMessageWithTimestamp::ChannelAnnouncement(timestamp, channel_announcement),
        );
    }

    fn save_channel_update(&self, channel_update: ChannelUpdate) {
        let mut state = self.inner.lock().expect("lock store");
        let op = channel_update.channel_outpoint.clone();
        let is_node1 = channel_update.is_update_of_node_1();
        let ts = channel_update.timestamp;
        let cursor = Cursor::new(ts, BroadcastMessageID::ChannelUpdate(op.clone()));
        state.channel_upd_ts.insert((op, is_node1), ts);
        state.messages.insert(
            cursor,
            BroadcastMessageWithTimestamp::ChannelUpdate(channel_update),
        );
    }

    fn save_node_announcement(&self, node_announcement: NodeAnnouncement) {
        let mut state = self.inner.lock().expect("lock store");
        let pk = node_announcement.node_id;
        let ts = node_announcement.timestamp;
        let cursor = Cursor::new(ts, BroadcastMessageID::NodeAnnouncement(pk));
        state.node_ann_ts.insert(pk, ts);
        state.messages.insert(
            cursor,
            BroadcastMessageWithTimestamp::NodeAnnouncement(node_announcement),
        );
    }

    fn get_channel_timestamps_iter(&self) -> impl IntoIterator<Item = (OutPoint, [u64; 3])> {
        let state = self.inner.lock().expect("lock store");
        let mut out = Vec::new();
        for (op, &ann_ts) in &state.channel_ann_ts {
            let n1 = state
                .channel_upd_ts
                .get(&(op.clone(), true))
                .copied()
                .unwrap_or(0);
            let n2 = state
                .channel_upd_ts
                .get(&(op.clone(), false))
                .copied()
                .unwrap_or(0);
            out.push((op.clone(), [ann_ts, n1, n2]));
        }
        out
    }

    fn delete_channel_timestamps(&self, outpoint: &OutPoint) {
        let mut state = self.inner.lock().expect("lock store");
        state.channel_ann_ts.remove(outpoint);
        state.channel_upd_ts.remove(&(outpoint.clone(), true));
        state.channel_upd_ts.remove(&(outpoint.clone(), false));
    }
}

impl NetworkGraphStateStore for InMemoryGraphStore {
    fn get_payment_session(
        &self,
        payment_hash: impl Into<PaymentSessionKey>,
    ) -> Option<PaymentSession> {
        let state = self.inner.lock().expect("lock store");
        state.sessions.get(&payment_hash.into()).cloned()
    }

    fn get_persisted_payment_status(
        &self,
        payment_hash: impl Into<PaymentSessionKey>,
    ) -> Option<PaymentStatus> {
        self.get_payment_session(payment_hash).map(|s| s.status)
    }

    fn get_all_payment_sessions(&self) -> Vec<PaymentSession> {
        let state = self.inner.lock().expect("lock store");
        state.sessions.values().cloned().collect()
    }

    fn get_payment_hashes_with_channel_index(&self) -> FiberHashSet<Hash256> {
        FiberHashSet::default()
    }

    fn reconcile_attempts_channel_index(&self) -> FiberHashSet<PaymentSessionKey> {
        FiberHashSet::default()
    }

    fn get_payment_sessions_with_status(&self, status: PaymentStatus) -> Vec<PaymentSession> {
        let state = self.inner.lock().expect("lock store");
        state
            .sessions
            .values()
            .filter(|s| s.status == status)
            .cloned()
            .collect()
    }

    fn get_payment_sessions_with_limit(
        &self,
        limit: usize,
        _after: Option<Hash256>,
        status: Option<PaymentStatus>,
    ) -> Vec<PaymentSession> {
        let state = self.inner.lock().expect("lock store");
        state
            .sessions
            .values()
            .filter(|s| status.is_none_or(|st| s.status == st))
            .take(limit)
            .cloned()
            .collect()
    }

    fn insert_payment_session(&self, session: PaymentSession) {
        let mut state = self.inner.lock().expect("lock store");
        state.sessions.insert(session.session_key(), session);
    }

    fn publish_payment_result(&self, _payment_hash: impl Into<PaymentSessionKey>) {}

    fn insert_payment_history_result(
        &mut self,
        channel_outpoint: OutPoint,
        direction: Direction,
        result: TimedResult,
    ) {
        let mut state = self.inner.lock().expect("lock store");
        state.history.insert((channel_outpoint, direction), result);
    }

    fn remove_channel_history(&mut self, channel_outpoint: &OutPoint) {
        let mut state = self.inner.lock().expect("lock store");
        state
            .history
            .remove(&(channel_outpoint.clone(), Direction::Forward));
        state
            .history
            .remove(&(channel_outpoint.clone(), Direction::Backward));
    }

    fn get_payment_history_results(&self) -> Vec<(OutPoint, Direction, TimedResult)> {
        let state = self.inner.lock().expect("lock store");
        state
            .history
            .iter()
            .map(|((op, dir), res)| (op.clone(), *dir, *res))
            .collect()
    }

    fn get_attempt(
        &self,
        payment_hash: impl Into<PaymentSessionKey>,
        attempt_id: u64,
    ) -> Option<Attempt> {
        let state = self.inner.lock().expect("lock store");
        state
            .attempts
            .get(&(payment_hash.into(), attempt_id))
            .cloned()
    }

    fn insert_attempt(&self, attempt: Attempt) {
        let mut state = self.inner.lock().expect("lock store");
        state
            .attempts
            .insert((attempt.session_key(), attempt.id), attempt);
    }

    fn get_attempts(&self, payment_hash: impl Into<PaymentSessionKey>) -> Vec<Attempt> {
        let key = payment_hash.into();
        let state = self.inner.lock().expect("lock store");
        state
            .attempts
            .iter()
            .filter(|((k, _), _)| k == &key)
            .map(|(_, a)| a.clone())
            .collect()
    }

    fn delete_attempts(&self, payment_hash: impl Into<PaymentSessionKey>) {
        let key = payment_hash.into();
        let mut state = self.inner.lock().expect("lock store");
        state.attempts.retain(|(k, _), _| k != &key);
    }

    fn delete_unsettled_attempts(&self, payment_hash: impl Into<PaymentSessionKey>) {
        let key = payment_hash.into();
        let mut state = self.inner.lock().expect("lock store");
        state
            .attempts
            .retain(|(k, _), a| k != &key || a.is_success());
    }

    fn clear_attempts_channel_index(&self, _payment_hash: impl Into<PaymentSessionKey>) {}

    fn get_pending_attempts_by_channel_outpoint(
        &self,
        _channel_outpoint: &OutPoint,
    ) -> Vec<Attempt> {
        Vec::new()
    }
}

impl ChannelActorStateStore for InMemoryGraphStore {
    fn trampoline_payment_session_for_tlc(
        &self,
        _payment_hash: Hash256,
        _channel_id: Hash256,
        _tlc_id: u64,
    ) -> Option<PaymentSessionKey> {
        None
    }

    fn get_ordinary_trampoline_context(&self, _payment_hash: Hash256) -> Option<TrampolineContext> {
        None
    }

    fn get_channel_actor_state(&self, _id: &Hash256) -> Option<ChannelActorState> {
        None
    }

    fn insert_channel_actor_state(&self, _state: ChannelActorState) {}

    fn move_channel_actor_state(&self, _old_id: &Hash256, _state: ChannelActorState) {}

    fn delete_channel_actor_state(&self, _id: &Hash256) {}

    fn get_channel_ids_by_pubkey(&self, _pubkey: &Pubkey) -> Vec<Hash256> {
        Vec::new()
    }

    fn get_channel_states(&self, _pubkey: Option<Pubkey>) -> Vec<(Pubkey, Hash256, ChannelState)> {
        Vec::new()
    }

    fn get_channel_state_by_outpoint(&self, _id: &OutPoint) -> Option<ChannelActorState> {
        None
    }

    fn get_all_channel_states(&self) -> Vec<ChannelActorState> {
        Vec::new()
    }

    fn insert_payment_custom_records(
        &self,
        _payment_hash: &Hash256,
        _custom_records: PaymentCustomRecords,
    ) {
    }

    fn get_payment_custom_records(&self, _payment_hash: &Hash256) -> Option<PaymentCustomRecords> {
        None
    }

    fn insert_payment_hold_tlc(&self, _payment_hash: Hash256, _hold_tlc: HoldTlc) {}

    fn remove_payment_hold_tlc(
        &self,
        _payment_hash: &Hash256,
        _channel_id: &Hash256,
        _tlc_id: u64,
    ) {
    }

    fn get_payment_hold_tlcs(&self, _payment_hash: Hash256) -> Vec<HoldTlc> {
        Vec::new()
    }

    fn get_node_hold_tlcs(&self) -> FiberHashMap<Hash256, Vec<HoldTlc>> {
        FiberHashMap::default()
    }

    fn get_onchain_tlc_settlement(
        &self,
        _channel_id: &Hash256,
        _tlc_id: TLCId,
        _payment_hash: &Hash256,
    ) -> Option<OnChainTlcSettlement> {
        None
    }

    fn store_shutdown_settlement_record(
        &self,
        _channel_id: &Hash256,
        _record: &ShutdownSettlementRecord,
    ) {
    }

    fn get_shutdown_settlement_record(
        &self,
        _channel_id: &Hash256,
    ) -> Option<ShutdownSettlementRecord> {
        None
    }

    fn delete_shutdown_settlement_record(&self, _channel_id: &Hash256) {}
}

/// Deterministic `payment_mpp_router` subsystem fuzzer.
pub struct PaymentMppRouterFuzzer;

impl DeterministicFuzzer for PaymentMppRouterFuzzer {
    fn name(&self) -> &'static str {
        "payment_mpp_router"
    }

    fn description(&self) -> &'static str {
        "Pure in-memory NetworkGraph routing, MPP splitting, expiry & dry_run fuzzer"
    }

    fn default_smoke_steps(&self) -> usize {
        256
    }

    fn run(&self, seed: u64, steps: usize) -> Result<FuzzReport> {
        fnn::simulation::run(seed, read_router_clock, || run_router_fuzz(seed, steps))
    }
}

/// Verifies every single-route invariant on `hops` built by `NetworkGraph::build_route`:
/// 1. Non-empty and within `MAX_ROUTE_HOPS`.
/// 2. Non-increasing amounts along the route (`hop[i].amount >= hop[i+1].amount`, fee >= 0).
/// 3. Total fee `<= max_fee_amount` (when set).
/// 4. Every hop's channel exists in `graph` and `hop.amount <= channel.capacity()`.
/// 5. Expiry monotonicity: `hop[i].expiry >= hop[i+1].expiry`, final hop `>= now + final_delta`,
///    and `first_hop.expiry <= now + tlc_expiry_limit` (when `hops.len() > 1` or within limit).
pub(crate) fn verify_route_invariants(
    hops: &[PaymentHopData],
    graph: &NetworkGraph<InMemoryGraphStore>,
    max_fee_amount: Option<u128>,
    now_ms: u64,
    final_tlc_expiry_delta: u64,
    tlc_expiry_limit: u64,
) -> Result<()> {
    if hops.is_empty() {
        bail!("built route has 0 hops");
    }
    if hops.len() > MAX_ROUTE_HOPS {
        bail!(
            "built route length {} exceeds MAX_ROUTE_HOPS {}",
            hops.len(),
            MAX_ROUTE_HOPS
        );
    }

    let first_amount = hops[0].amount;
    let last_amount = hops.last().expect("non-empty").amount;
    if first_amount < last_amount {
        bail!("negative route fee: first_amount={first_amount} < last_amount={last_amount}");
    }
    let total_fee = first_amount - last_amount;
    if let Some(limit) = max_fee_amount {
        if total_fee > limit {
            bail!("route fee {total_fee} exceeds max_fee_amount {limit}");
        }
    }

    for i in 0..hops.len() {
        let hop = &hops[i];
        // The last hop is the target receiver sentinel (funding_tx_hash == Hash256::default()).
        if i + 1 < hops.len() {
            let next = &hops[i + 1];
            if hop.amount < next.amount {
                bail!(
                    "hop[{i}].amount {} < hop[{}].amount {} (negative hop fee)",
                    hop.amount,
                    i + 1,
                    next.amount
                );
            }
            if hop.expiry < next.expiry {
                bail!(
                    "expiry monotonicity violated: hop[{i}].expiry {} < hop[{}].expiry {}",
                    hop.expiry,
                    i + 1,
                    next.expiry
                );
            }
            if hop.funding_tx_hash != Hash256::default() {
                let op = OutPoint::new(hop.funding_tx_hash.into(), 0);
                let Some(ch) = graph.get_channel(&op) else {
                    bail!("hop[{i}] references unknown channel outpoint {op:?}");
                };
                if hop.amount > ch.capacity() {
                    bail!(
                        "hop[{i}].amount {} exceeds channel capacity {}",
                        hop.amount,
                        ch.capacity()
                    );
                }
            }
        }
    }

    let final_expiry = hops.last().expect("non-empty").expiry;
    let min_final_expiry = now_ms.saturating_add(final_tlc_expiry_delta);
    if final_expiry < min_final_expiry {
        bail!(
            "final hop expiry {final_expiry} < now + final_tlc_expiry_delta ({min_final_expiry})"
        );
    }

    let first_expiry = hops[0].expiry;
    let max_allowed_expiry = now_ms.saturating_add(tlc_expiry_limit);
    if first_expiry > max_allowed_expiry {
        bail!(
            "first hop expiry {first_expiry} exceeds now + tlc_expiry_limit ({max_allowed_expiry})"
        );
    }

    Ok(())
}

/// Verifies MPP multi-part payment invariants:
/// - `1 <= parts.len() <= max_parts`
/// - Exact sum of receiver amounts equals `target_amount` (no overpay/underpay)
/// - Total fee across all parts `<= max_fee_amount` (when set)
pub(crate) fn verify_mpp_parts_sum(
    parts: &[Attempt],
    target_amount: u128,
    max_parts: usize,
    max_fee_amount: Option<u128>,
) -> Result<()> {
    if parts.is_empty() || parts.len() > max_parts {
        bail!(
            "MPP part count {} out of valid range 1..={max_parts}",
            parts.len()
        );
    }
    let mut sum_received = 0u128;
    let mut sum_fee = 0u128;
    for part in parts {
        let recv = part.route.receiver_amount();
        if recv == 0 {
            bail!("MPP part {} has zero receiver_amount", part.id);
        }
        sum_received = sum_received
            .checked_add(recv)
            .ok_or_else(|| anyhow::anyhow!("MPP receiver amount sum overflow"))?;
        sum_fee = sum_fee
            .checked_add(part.route.fee())
            .ok_or_else(|| anyhow::anyhow!("MPP fee sum overflow"))?;
    }
    if sum_received != target_amount {
        bail!(
            "MPP exact sum violated: sum_received={sum_received} != target_amount={target_amount}"
        );
    }
    if let Some(limit) = max_fee_amount {
        if sum_fee > limit {
            bail!("MPP total fee {sum_fee} exceeds max_fee_amount {limit}");
        }
    }
    Ok(())
}

/// Verifies `dry_run` did not mutate any graph or store state.
pub(crate) fn verify_dry_run_side_effect_free(
    before: &DryRunSnapshot,
    after: &DryRunSnapshot,
) -> Result<()> {
    if before != after {
        bail!("dry_run mutated state!\n  before={before:?}\n  after={after:?}");
    }
    Ok(())
}

fn deterministic_keypair(rng: &mut SimPrng) -> (Privkey, Pubkey) {
    loop {
        let mut bytes = rng.random_array::<32>();
        bytes[0] |= 1;
        if let Ok(sk) = secp256k1::SecretKey::from_slice(&bytes) {
            let privkey = Privkey::from(sk);
            let pk = privkey.pubkey();
            return (privkey, pk);
        }
    }
}

struct GraphChannelMeta {
    outpoint: OutPoint,
    node1: Pubkey,
    node2: Pubkey,
    capacity: u128,
}

fn build_mpp_routes_in_memory(
    graph: &NetworkGraph<InMemoryGraphStore>,
    session: &mut PaymentSession,
) -> std::result::Result<Vec<(Attempt, Vec<PaymentHopData>)>, String> {
    let source = graph.get_source_pubkey();
    let is_self_pay = source == session.request.target_pubkey;
    let mut remain_amount = session.remain_amount();
    let mut max_fee = session.remain_fee_amount();
    let mut result = Vec::new();

    if remain_amount == 0 {
        return Err("remain_amount is zero".to_owned());
    }

    let mut channel_stats = GraphChannelStat::new(None);
    let amount_low_bound = Some(1u128);
    let mut attempt_id = session.attempts().map(|a| a.id).max().unwrap_or(0);
    let mut target_amount = remain_amount;
    let mut single_path_max = None;

    if session.max_parts() > 1 && !is_self_pay {
        let path_max = graph
            .find_path_max_capacity(&SendPaymentState::with_channel_stats(
                session.request.clone(),
                channel_stats.clone(),
            ))
            .map_err(|e| format!("{e:?}"))?;
        if path_max.saturating_mul(session.max_parts() as u128) < remain_amount {
            return Err("insufficient MPP path capacity".to_owned());
        }
        single_path_max = Some(path_max);
    }

    let max_new_parts = session.max_parts();
    while result.len() < max_new_parts && remain_amount > 0 {
        let payment_state =
            SendPaymentState::with_channel_stats(session.request.clone(), channel_stats.clone());
        let hops = graph
            .build_route(target_amount, amount_low_bound, max_fee, &payment_state)
            .map_err(|e| format!("{e:?}"))?;

        let new_attempt_id = if session.is_dry_run() {
            0
        } else {
            attempt_id += 1;
            attempt_id
        };
        let attempt = session.new_attempt(
            new_attempt_id,
            source,
            session.request.target_pubkey,
            hops.clone(),
        );
        for (from, channel_outpoint, amount) in attempt.route.channel_outpoints() {
            if let Some(sent_node) = graph.get_channel_sent_node(channel_outpoint, from) {
                channel_stats.add_channel(channel_outpoint, sent_node, amount);
            }
        }
        let current_amount = attempt.route.receiver_amount();
        let Some(next_remain) = remain_amount.checked_sub(current_amount) else {
            return Err("route amount exceeds remaining amount".to_owned());
        };
        remain_amount = next_remain;
        target_amount = match single_path_max {
            Some(single) => single.min(remain_amount),
            None => remain_amount,
        };
        if let Some(fee) = max_fee {
            let Some(next_fee) = fee.checked_sub(attempt.route.fee()) else {
                return Err("max_fee exceeded".to_owned());
            };
            max_fee = Some(next_fee);
        }
        result.push((attempt, hops));
        let remaining_slots = session.max_parts().saturating_sub(result.len());
        if remain_amount > 0
            && remain_amount > current_amount.saturating_mul(remaining_slots as u128)
        {
            break;
        }
    }

    if remain_amount > 0 {
        return Err("failed to build enough MPP routes".to_owned());
    }

    if !session.is_dry_run() {
        for (attempt, _) in &result {
            session.append_attempt(attempt.clone());
        }
    }

    Ok(result)
}

fn run_router_fuzz(seed: u64, steps: usize) -> Result<FuzzReport> {
    let mut rng = SimPrng::from_seed(seed);
    let chain_hash = get_chain_hash();
    let mut now_ms = 1_700_000_000_000u64;
    ROUTER_VIRTUAL_CLOCK_MS.with(|c| c.set(now_ms));

    let store = InMemoryGraphStore::default();

    // Generate 7 deterministic nodes with sorted pubkeys.
    let node_count = 7usize;
    let mut nodes: Vec<Pubkey> = (0..node_count)
        .map(|_| deterministic_keypair(&mut rng).1)
        .collect();
    nodes.sort();

    for (i, &pk) in nodes.iter().enumerate() {
        let mut features = FeatureVector::default();
        features.set_basic_mpp_optional();
        let ann = NodeAnnouncement {
            signature: None,
            features,
            timestamp: now_ms + i as u64,
            node_id: pk,
            version: "0.5.0".to_owned(),
            node_name: AnnouncedNodeName::from_string(&format!("node-{i}")).expect("valid name"),
            addresses: vec![],
            chain_hash,
            auto_accept_min_ckb_funding_amount: 100_0000_0000,
            udt_cfg_infos: UdtCfgInfos::default(),
        };
        store.save_node_announcement(ann);
    }

    // Build a connected multi-path topology with parallel channels so MPP can split!
    // Edges: (0,1)x2, (0,2)x2, (1,3), (2,3), (1,4), (2,4), (3,5)x2, (4,5)x2, (5,6)x2, (3,6), (4,6)
    let edge_pairs: &[(usize, usize)] = &[
        (0, 1),
        (0, 1),
        (0, 2),
        (0, 2),
        (1, 3),
        (2, 3),
        (1, 4),
        (2, 4),
        (3, 5),
        (3, 5),
        (4, 5),
        (4, 5),
        (5, 6),
        (5, 6),
        (3, 6),
        (4, 6),
    ];

    let mut channels = Vec::with_capacity(edge_pairs.len());
    for (idx, &(u, v)) in edge_pairs.iter().enumerate() {
        let (node1, node2) = if nodes[u] < nodes[v] {
            (nodes[u], nodes[v])
        } else {
            (nodes[v], nodes[u])
        };
        let mut tx_hash = [0u8; 32];
        tx_hash[0] = (idx + 1) as u8;
        tx_hash[1] = (seed & 0xFF) as u8;
        let outpoint = OutPoint::new(tx_hash.pack(), 0);
        let capacity = rng.range_u64(5_000, 50_000) as u128;
        let ckb_key = secp256k1::PublicKey::from_slice(&node1.0)
            .expect("valid secp256k1 pubkey")
            .x_only_public_key()
            .0;
        let ann = ChannelAnnouncement {
            node1_signature: None,
            node2_signature: None,
            ckb_signature: None,
            features: 0,
            chain_hash,
            channel_outpoint: outpoint.clone(),
            node1_id: node1,
            node2_id: node2,
            ckb_key,
            capacity,
            udt_type_script: None,
        };
        let ann_ts = now_ms + 100 + idx as u64 * 10;
        store.save_channel_announcement(ann_ts, ann);

        for is_node1 in [true, false] {
            let upd = ChannelUpdate {
                signature: None,
                chain_hash,
                channel_outpoint: outpoint.clone(),
                timestamp: ann_ts + 1 + u64::from(!is_node1),
                message_flags: if is_node1 {
                    ChannelUpdateMessageFlags::UPDATE_OF_NODE1
                } else {
                    ChannelUpdateMessageFlags::UPDATE_OF_NODE2
                },
                channel_flags: ChannelUpdateChannelFlags::empty(),
                tlc_expiry_delta: rng.range_u64(MIN_TLC_EXPIRY_DELTA, MIN_TLC_EXPIRY_DELTA * 3),
                tlc_minimum_value: rng.range_u64(0, 500) as u128,
                tlc_fee_proportional_millionths: rng.range_u64(0, 5_000) as u128,
            };
            store.save_channel_update(upd);
        }

        channels.push(GraphChannelMeta {
            outpoint,
            node1,
            node2,
            capacity,
        });
    }

    now_ms += 10_000;
    ROUTER_VIRTUAL_CLOCK_MS.with(|c| c.set(now_ms));

    // Bootstrap with an external dummy source so `NetworkGraph::new` loads all gossip
    // channels (including those incident to `nodes[0]`), then switch source to `nodes[0]`.
    let bootstrap_source = deterministic_keypair(&mut rng).1;
    let source = nodes[0];
    let mut graph = NetworkGraph::new(store.clone(), bootstrap_source, true);
    graph.simulation_set_source(source);

    let mut digest_buf = Vec::with_capacity(steps * 16);
    let mut invariants_checked = 0u64;
    let mut single_routes_ok = 0u64;
    let mut mpp_routes_ok = 0u64;
    let mut mpp_multi_part_splits = 0u64;
    let mut dry_runs_checked = 0u64;
    let mut channel_updates_applied = 0u64;
    let mut history_updates_applied = 0u64;
    let mut route_failures = 0u64;

    // Keep all 4 operation categories active with randomized Groce-style weights.
    let op_weights = rng.enum_weights::<4>(4);

    for step in 0..steps {
        now_ms += rng.range_u64(10, 500);
        ROUTER_VIRTUAL_CLOCK_MS.with(|c| c.set(now_ms));

        let op = rng.choose_weighted(&op_weights);
        match op {
            0 => {
                // Mutate channel parameters (fee rate, expiry delta, min value, enable/disable).
                let ch_idx = rng.index(channels.len());
                let ch = &channels[ch_idx];
                let is_node1 = rng.bool();
                let disabled = rng.chance(Ratio::new(1, 6));
                let tlc_expiry_delta = match rng.range_u64(0, 3) {
                    0 => MIN_TLC_EXPIRY_DELTA,
                    1 => rng.range_u64(MIN_TLC_EXPIRY_DELTA, MIN_TLC_EXPIRY_DELTA * 4),
                    2 => MAX_PAYMENT_TLC_EXPIRY_LIMIT / 10,
                    _ => rng.range_u64(MIN_TLC_EXPIRY_DELTA, MIN_TLC_EXPIRY_DELTA * 2),
                };
                let upd = ChannelUpdate {
                    signature: None,
                    chain_hash,
                    channel_outpoint: ch.outpoint.clone(),
                    timestamp: now_ms,
                    message_flags: if is_node1 {
                        ChannelUpdateMessageFlags::UPDATE_OF_NODE1
                    } else {
                        ChannelUpdateMessageFlags::UPDATE_OF_NODE2
                    },
                    channel_flags: if disabled {
                        ChannelUpdateChannelFlags::DISABLED
                    } else {
                        ChannelUpdateChannelFlags::empty()
                    },
                    tlc_expiry_delta,
                    tlc_minimum_value: rng.range_u64(0, 1_000) as u128,
                    tlc_fee_proportional_millionths: rng.range_u64(0, 10_000) as u128,
                };
                graph.simulation_apply_channel_update(upd);
                if graph.get_channel(&ch.outpoint).is_none() {
                    bail!("step {step}: channel disappeared after simulation_apply_channel_update");
                }
                invariants_checked += 1;
                channel_updates_applied += 1;
                digest_buf.push(0);
                digest_buf.push(ch_idx as u8);
                digest_buf.push(disabled as u8);
            }
            1 => {
                // Record simulated payment success/failure into PaymentHistory.
                let ch_idx = rng.index(channels.len());
                let ch = &channels[ch_idx];
                let dir = if rng.bool() {
                    Direction::Forward
                } else {
                    Direction::Backward
                };
                let success = rng.bool();
                let amt = rng.range_u64(1, ch.capacity as u64) as u128;
                graph.simulation_record_payment_result(
                    ch.outpoint.clone(),
                    dir,
                    amt,
                    success,
                    now_ms,
                );
                let prob = graph.simulation_eval_probability(
                    ch.node1,
                    ch.node2,
                    &ch.outpoint,
                    amt,
                    ch.capacity,
                );
                if !(0.0..=1.0).contains(&prob) || !prob.is_finite() {
                    bail!(
                        "step {step}: invalid probability {prob} from simulation_eval_probability"
                    );
                }
                invariants_checked += 1;
                history_updates_applied += 1;
                digest_buf.push(1);
                digest_buf.push(ch_idx as u8);
                digest_buf.push(success as u8);
            }
            2 => {
                // Single-path or MPP route build + payment session verification.
                let target_idx = rng.range_usize(1, node_count - 1);
                let target = nodes[target_idx];
                let allow_mpp = rng.chance(Ratio::new(2, 3));
                let max_parts = if allow_mpp { rng.range_u64(2, 4) } else { 1 };
                let amount = match rng.range_u64(0, 4) {
                    0 => rng.range_u64(1, 50) as u128, // dust
                    1 => rng.range_u64(500, 10_000) as u128,
                    2 => rng.range_u64(10_000, 35_000) as u128,
                    3 => rng.range_u64(35_000, 75_000) as u128, // often requires MPP split
                    _ => rng.range_u64(75_000, 120_000) as u128, // boundary / over-capacity
                };
                let max_fee_amount = Some(rng.range_u64(500, 50_000) as u128);
                let final_delta = rng.range_u64(MIN_TLC_EXPIRY_DELTA, MIN_TLC_EXPIRY_DELTA * 2);
                let expiry_limit = MAX_PAYMENT_TLC_EXPIRY_LIMIT;
                let payment_hash = Hash256::from(rng.random_array::<32>());

                let Ok(req) = build_payment_request(
                    target,
                    amount,
                    payment_hash,
                    allow_mpp,
                    max_parts,
                    max_fee_amount,
                    final_delta,
                    expiry_limit,
                    false,
                ) else {
                    continue;
                };

                let mut session = PaymentSession::new_session(&store, req.clone(), 3);
                match build_mpp_routes_in_memory(&graph, &mut session) {
                    Ok(built) => {
                        let attempts: Vec<Attempt> = built.iter().map(|(a, _)| a.clone()).collect();
                        for (_, hops) in &built {
                            verify_route_invariants(
                                hops,
                                &graph,
                                max_fee_amount,
                                now_ms,
                                final_delta,
                                expiry_limit,
                            )?;
                            invariants_checked += 1;
                        }
                        verify_mpp_parts_sum(
                            &attempts,
                            amount,
                            max_parts as usize,
                            max_fee_amount,
                        )?;
                        invariants_checked += 1;

                        if allow_mpp {
                            mpp_routes_ok += 1;
                            if attempts.len() > 1 {
                                mpp_multi_part_splits += 1;
                            }
                        } else {
                            single_routes_ok += 1;
                        }

                        // Persist session & attempts to verify in-memory store consistency.
                        store.insert_payment_session(session.clone());
                        for attempt in &attempts {
                            store.insert_attempt(attempt.clone());
                        }
                        let loaded = store.get_attempts(session.session_key());
                        if loaded.len() != attempts.len() {
                            bail!(
                                "step {step}: stored attempts count {} != built {}",
                                loaded.len(),
                                attempts.len()
                            );
                        }
                        invariants_checked += 1;

                        digest_buf.push(2);
                        digest_buf.push(attempts.len() as u8);
                        digest_buf.extend_from_slice(&(amount as u32).to_le_bytes());
                    }
                    Err(_) => {
                        route_failures += 1;
                        digest_buf.push(2);
                        digest_buf.push(0xFF);
                    }
                }
            }
            _ => {
                // `dry_run = true` route/MPP build: MUST be strictly side-effect-free!
                let before = store.snapshot(&graph);

                let target_idx = rng.range_usize(1, node_count - 1);
                let target = nodes[target_idx];
                let allow_mpp = rng.bool();
                let max_parts = if allow_mpp { rng.range_u64(2, 4) } else { 1 };
                let amount = rng.range_u64(100, 60_000) as u128;
                let max_fee_amount = Some(rng.range_u64(500, 50_000) as u128);
                let final_delta = MIN_TLC_EXPIRY_DELTA;
                let expiry_limit = MAX_PAYMENT_TLC_EXPIRY_LIMIT;
                let payment_hash = Hash256::from(rng.random_array::<32>());

                if let Ok(req) = build_payment_request(
                    target,
                    amount,
                    payment_hash,
                    allow_mpp,
                    max_parts,
                    max_fee_amount,
                    final_delta,
                    expiry_limit,
                    true,
                ) {
                    let mut session = PaymentSession::new_session(&store, req, 1);
                    if let Ok(built) = build_mpp_routes_in_memory(&graph, &mut session) {
                        let attempts: Vec<Attempt> = built.iter().map(|(a, _)| a.clone()).collect();
                        for (_, hops) in &built {
                            verify_route_invariants(
                                hops,
                                &graph,
                                max_fee_amount,
                                now_ms,
                                final_delta,
                                expiry_limit,
                            )?;
                            invariants_checked += 1;
                        }
                        verify_mpp_parts_sum(
                            &attempts,
                            amount,
                            max_parts as usize,
                            max_fee_amount,
                        )?;
                        invariants_checked += 1;
                    }
                }

                let after = store.snapshot(&graph);
                verify_dry_run_side_effect_free(&before, &after)?;
                invariants_checked += 1;
                dry_runs_checked += 1;

                digest_buf.push(3);
                digest_buf.push(target_idx as u8);
            }
        }
    }

    let mut metrics = BTreeMap::new();
    metrics.insert(
        "channel_updates_applied".to_owned(),
        channel_updates_applied,
    );
    metrics.insert("dry_runs_checked".to_owned(), dry_runs_checked);
    metrics.insert(
        "history_updates_applied".to_owned(),
        history_updates_applied,
    );
    metrics.insert("mpp_multi_part_splits".to_owned(), mpp_multi_part_splits);
    metrics.insert("mpp_routes_ok".to_owned(), mpp_routes_ok);
    metrics.insert("route_failures".to_owned(), route_failures);
    metrics.insert("single_routes_ok".to_owned(), single_routes_ok);

    // Silence unused-field warning on GraphChannelMeta::node1/node2 if any.
    let _distinct_nodes: BTreeSet<Pubkey> =
        channels.iter().flat_map(|c| [c.node1, c.node2]).collect();

    Ok(FuzzReport {
        fuzzer: "payment_mpp_router",
        seed,
        steps,
        state_digest: hash_fuzz_state("payment_mpp_router", &digest_buf),
        invariants_checked,
        metrics,
    })
}

#[allow(clippy::too_many_arguments)]
fn build_payment_request(
    target: Pubkey,
    amount: u128,
    payment_hash: Hash256,
    allow_mpp: bool,
    max_parts: u64,
    max_fee_amount: Option<u128>,
    final_tlc_expiry_delta: u64,
    tlc_expiry_limit: u64,
    dry_run: bool,
) -> std::result::Result<SendPaymentData, String> {
    let mut builder = SendPaymentDataBuilder::new(target, amount, payment_hash)
        .final_tlc_expiry_delta(final_tlc_expiry_delta)
        .tlc_expiry_limit(tlc_expiry_limit)
        .max_fee_amount(max_fee_amount)
        .allow_mpp(allow_mpp)
        .dry_run(dry_run);
    if allow_mpp {
        builder = builder.max_parts(Some(max_parts));
    }
    builder.build()
}
