//! Native test hooks used by the deterministic simulation harness.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;
use std::time::Duration;

use fiber_types::{Hash256, PaymentSessionKey, Pubkey};
use ractor::{ActorCell, ActorId};
use rand::RngCore;
use tokio::sync::oneshot;

use crate::store::Store;

#[cfg(not(target_arch = "wasm32"))]
pub use crate::cch::trackers::{
    InvoiceTrackingReservationResult, LndConnectionInfo, LndTrackerActor, LndTrackerArgs,
    LndTrackerMessage,
};
pub use crate::fiber::gossip_policy::{
    ByteRateLimitConfig, ChannelUpdateLimiter, ChannelUpdateLimiterKey,
    ChannelUpdateRateLimitConfig, GossipBanConfig, GossipPolicyConfig, GossipPolicyState,
    GossipViolation,
};
pub use crate::fiber::network::{
    start_node, SimulatedNode, SimulatedPeerAdmission, SimulatedPeerPolicy,
};
pub use crate::store::store_impl::ChannelRecords;

thread_local! {
    static ENVIRONMENT: RefCell<Option<Environment>> = const { RefCell::new(None) };
}

/// Deterministic zero-float `Xoshiro256++` PRNG used per-runtime inside simulation so Tokio
/// task poll ordering on one node can never perturb another node's RNG stream.
struct SimRng {
    s: [u64; 4],
}

impl SimRng {
    fn from_seed(seed: u64, slot: u64) -> Self {
        let mut h = ckb_hash::new_blake2b();
        h.update(b"fiber-sim-runtime-rng-v1");
        h.update(&seed.to_le_bytes());
        h.update(&slot.to_le_bytes());
        let mut digest = [0u8; 32];
        h.finalize(&mut digest);
        let mut s = [
            u64::from_le_bytes(digest[0..8].try_into().unwrap()),
            u64::from_le_bytes(digest[8..16].try_into().unwrap()),
            u64::from_le_bytes(digest[16..24].try_into().unwrap()),
            u64::from_le_bytes(digest[24..32].try_into().unwrap()),
        ];
        if s == [0; 4] {
            s[0] = 0x9E37_79B9_7F4A_7C15;
        }
        Self { s }
    }

    #[inline]
    fn next_u64_inner(&mut self) -> u64 {
        let result = self.s[0]
            .wrapping_add(self.s[3])
            .rotate_left(23)
            .wrapping_add(self.s[0]);
        let t = self.s[1] << 17;
        self.s[2] ^= self.s[0];
        self.s[3] ^= self.s[1];
        self.s[1] ^= self.s[2];
        self.s[0] ^= self.s[3];
        self.s[2] ^= t;
        self.s[3] = self.s[3].rotate_left(45);
        result
    }
}

impl RngCore for SimRng {
    fn next_u32(&mut self) -> u32 {
        (self.next_u64_inner() >> 32) as u32
    }

    fn next_u64(&mut self) -> u64 {
        self.next_u64_inner()
    }

    fn fill_bytes(&mut self, dest: &mut [u8]) {
        let mut chunks = dest.chunks_exact_mut(8);
        for chunk in &mut chunks {
            chunk.copy_from_slice(&self.next_u64_inner().to_le_bytes());
        }
        let rem = chunks.into_remainder();
        if !rem.is_empty() {
            let tail = self.next_u64_inner().to_le_bytes();
            rem.copy_from_slice(&tail[..rem.len()]);
        }
    }
}

struct Environment {
    seed: u64,
    fallback_rng: SimRng,
    runtime_slot_map: HashMap<tokio::runtime::Id, u64>,
    per_runtime_rngs: BTreeMap<u64, SimRng>,
    next_auto_slot: u64,
    pauses: BTreeMap<(PausePoint, Option<Pubkey>, Hash256), Pause>,
    mailbox_delays: BTreeMap<ActorId, MailboxRule>,
    settlements: Option<Vec<TlcSettlement>>,
    received_settlements: BTreeMap<(Hash256, Pubkey, u64), ReceivedTlcFulfillRecord>,
    pruned_final_received_fulfills:
        BTreeMap<(Pubkey, Hash256), BTreeMap<(Hash256, u64), PrunedReceivedFulfill>>,
    pruned_payer_offered_fulfills:
        BTreeMap<(Pubkey, Hash256), BTreeMap<(Hash256, u64), PrunedPayerOfferedFulfill>>,
    pruned_relay_offered_fulfills:
        BTreeMap<Pubkey, BTreeMap<(Hash256, u64), PrunedRelayOfferedFulfill>>,
    musig2_nonces: BTreeMap<[u8; 66], [u8; 32]>,
    musig2_staged_nonces: Vec<([u8; 66], [u8; 32])>,
    musig2_staging_depth: u32,
    musig2_nonce_reuses: Vec<([u8; 66], [u8; 32], [u8; 32])>,
    nonce_rotations: BTreeMap<(Hash256, Pubkey, u64, u8), u64>,
    hold_timers_armed: BTreeMap<(ActorId, Hash256, Hash256, u64), u64>,
    live_payment_actors: BTreeMap<ActorId, PaymentSessionKey>,
    active_hot_path_tasks: Vec<(tokio::task::Id, &'static str, u64, u64)>,
    peak_hot_path_channel_work: BTreeMap<&'static str, (u64, u64)>,
    marks: BTreeMap<&'static str, u64>,
    marks_suppressed: u32,
}

struct Pause {
    preceding_hits: usize,
    reached: oneshot::Sender<()>,
    resume: oneshot::Receiver<()>,
}

/// Installs test entropy, clock and fault hooks for a complete simulation run.
/// Run all simulated hosts on this thread.
pub fn run<T>(seed: u64, clock: fn() -> Option<u64>, run: impl FnOnce() -> T) -> T {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            ENVIRONMENT.take();
            crate::ckb::held_cells::reset_for_simulation();
        }
    }

    crate::ckb::held_cells::reset_for_simulation();
    ENVIRONMENT.with_borrow_mut(|environment| {
        assert!(environment.is_none(), "cannot nest Fiber simulations");
        *environment = Some(Environment {
            seed,
            fallback_rng: SimRng::from_seed(seed, u64::MAX),
            runtime_slot_map: HashMap::new(),
            per_runtime_rngs: BTreeMap::new(),
            next_auto_slot: 1_000_000,
            pauses: BTreeMap::new(),
            mailbox_delays: BTreeMap::new(),
            settlements: None,
            received_settlements: BTreeMap::new(),
            pruned_final_received_fulfills: BTreeMap::new(),
            pruned_payer_offered_fulfills: BTreeMap::new(),
            pruned_relay_offered_fulfills: BTreeMap::new(),
            musig2_nonces: BTreeMap::new(),
            musig2_staged_nonces: Vec::new(),
            musig2_staging_depth: 0,
            musig2_nonce_reuses: Vec::new(),
            nonce_rotations: BTreeMap::new(),
            hold_timers_armed: BTreeMap::new(),
            live_payment_actors: BTreeMap::new(),
            active_hot_path_tasks: Vec::new(),
            peak_hot_path_channel_work: BTreeMap::new(),
            marks: BTreeMap::new(),
            marks_suppressed: 0,
        });
    });
    let _reset = Reset;
    fiber_types::with_simulation_clock(clock, run)
}

/// Build a Biscuit token using the active deterministic simulation RNG rather than host `OsRng`.
#[cfg(feature = "lsp")]
pub fn build_biscuit(
    builder: biscuit_auth::builder::BiscuitBuilder,
    root: &biscuit_auth::KeyPair,
) -> Result<biscuit_auth::Biscuit, biscuit_auth::error::Token> {
    struct SimBiscuitRng;

    impl secp256k1::rand::RngCore for SimBiscuitRng {
        fn next_u32(&mut self) -> u32 {
            let mut buf = [0u8; 4];
            self.fill_bytes(&mut buf);
            u32::from_le_bytes(buf)
        }

        fn next_u64(&mut self) -> u64 {
            let mut buf = [0u8; 8];
            self.fill_bytes(&mut buf);
            u64::from_le_bytes(buf)
        }

        fn fill_bytes(&mut self, dest: &mut [u8]) {
            with_random(|rng| rng.fill_bytes(dest));
        }

        fn try_fill_bytes(&mut self, dest: &mut [u8]) -> Result<(), secp256k1::rand::Error> {
            self.fill_bytes(dest);
            Ok(())
        }
    }

    impl secp256k1::rand::CryptoRng for SimBiscuitRng {}

    let mut rng = SimBiscuitRng;
    builder.build_with_rng(
        root,
        biscuit_auth::datalog::SymbolTable::default(),
        &mut rng,
    )
}

/// Bind `runtime_id` to an explicit deterministic RNG slot (for example, Turmoil node index)
/// so every simulated node/wallet gets an isolated RNG stream independent of Tokio poll ordering
/// and process-local `tokio::runtime::Id` numbering.
pub fn register_runtime_rng_slot(runtime_id: tokio::runtime::Id, slot: u64) {
    ENVIRONMENT.with_borrow_mut(|environment| {
        if let Some(env) = environment.as_mut() {
            env.runtime_slot_map.insert(runtime_id, slot);
            let seed = env.seed;
            env.per_runtime_rngs
                .entry(slot)
                .or_insert_with(|| SimRng::from_seed(seed, slot));
        }
    });
}

fn current_rng_mut(env: &mut Environment) -> &mut SimRng {
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return &mut env.fallback_rng;
    };
    let rt_id = handle.id();
    let slot = *env.runtime_slot_map.entry(rt_id).or_insert_with(|| {
        let s = env.next_auto_slot;
        env.next_auto_slot = env.next_auto_slot.saturating_add(1);
        s
    });
    let seed = env.seed;
    env.per_runtime_rngs
        .entry(slot)
        .or_insert_with(|| SimRng::from_seed(seed, slot))
}

pub(crate) fn is_running() -> bool {
    ENVIRONMENT.with_borrow(Option::is_some)
}

pub(crate) fn with_random<T>(f: impl FnOnce(&mut dyn rand::RngCore) -> T) -> T {
    ENVIRONMENT.with_borrow_mut(|environment| {
        let env = environment.as_mut().expect("active simulation");
        f(current_rng_mut(env))
    })
}

/// Fill `dest` from the active deterministic simulation RNG.
pub fn fill_random(dest: &mut [u8]) {
    with_random(|rng| rng.fill_bytes(dest));
}

/// Fill `dest` from the active deterministic simulation RNG if a simulation is running.
pub fn try_fill_random(dest: &mut [u8]) -> bool {
    ENVIRONMENT.with_borrow_mut(|environment| {
        if let Some(env) = environment.as_mut() {
            current_rng_mut(env).fill_bytes(dest);
            true
        } else {
            false
        }
    })
}

/// Derive simulation entropy from a logical owner rather than task scheduling order.
pub(crate) fn keyed_random(domain: &[u8], context: &[u8]) -> [u8; 32] {
    ENVIRONMENT.with_borrow(|environment| {
        let seed = environment.as_ref().expect("active simulation").seed;
        let mut material = Vec::with_capacity(8 + domain.len() + context.len());
        material.extend_from_slice(&seed.to_le_bytes());
        material.extend_from_slice(domain);
        material.extend_from_slice(context);
        ckb_hash::blake2b_256(&material)
    })
}

/// Return a deterministic per-key rotation sequence so reconnect nonce refreshes generate
/// distinct nonces instead of colliding with the initial allocation.
pub(crate) fn next_nonce_rotation(
    channel_id: Hash256,
    owner: Pubkey,
    number: u64,
    purpose: u8,
) -> u64 {
    ENVIRONMENT.with_borrow_mut(|environment| {
        let rotations = &mut environment
            .as_mut()
            .expect("active simulation")
            .nonce_rotations;
        let entry = rotations
            .entry((channel_id, owner, number, purpose))
            .or_insert(0);
        let current = *entry;
        *entry = current.saturating_add(1);
        current
    })
}

/// Record that `actor` armed a `send_after` timer for `TimeoutHoldTlc(payment_hash, channel_id, tlc_id)`.
/// Within a single actor lifecycle (`ActorId`), arming the same hold TLC more than once indicates
/// a timer leak (e.g. re-arming on periodic `CheckChannels` sweeps).
pub fn record_hold_timer_armed(
    actor: ActorId,
    payment_hash: Hash256,
    channel_id: Hash256,
    tlc_id: u64,
) {
    ENVIRONMENT.with_borrow_mut(|environment| {
        if let Some(env) = environment.as_mut() {
            let entry = env
                .hold_timers_armed
                .entry((actor, payment_hash, channel_id, tlc_id))
                .or_insert(0);
            *entry = entry.saturating_add(1);
        }
    });
}

/// Return the total number of distinct `(actor, payment_hash, channel_id, tlc_id)` hold-TLC
/// timeout timers observed during the active simulation run.
pub fn hold_timers_armed_count() -> usize {
    ENVIRONMENT.with_borrow(|environment| {
        environment
            .as_ref()
            .map_or(0, |env| env.hold_timers_armed.len())
    })
}

/// Return any `(actor, payment_hash, channel_id, tlc_id, arm_count)` entries whose hold-TLC
/// timeout timer was armed more than once within the same actor lifecycle.
pub fn duplicate_hold_timers() -> Vec<(ActorId, Hash256, Hash256, u64, u64)> {
    ENVIRONMENT.with_borrow(|environment| {
        let Some(env) = environment.as_ref() else {
            return Vec::new();
        };
        env.hold_timers_armed
            .iter()
            .filter_map(|(&(actor, payment_hash, channel_id, tlc_id), &count)| {
                (count > 1).then_some((actor, payment_hash, channel_id, tlc_id, count))
            })
            .collect()
    })
}

/// Read the persisted channel records atomically and reject a partial pair.
pub fn channel_records(store: &Store, channel: &Hash256) -> Option<ChannelRecords> {
    store.simulation_channel_records(channel)
}

/// Compare a published cache entry against persisted bytes while the harness holds time still.
/// Returns `None` if there is no published cache entry.
pub fn cached_channel_matches_disk(store: &Store, channel: &Hash256) -> Option<bool> {
    store.simulation_cached_channel_matches_disk(channel)
}

/// Read the raw outpoint index, including entries for a missing channel.
pub fn indexed_funding_outpoints(
    store: &Store,
    channel: &Hash256,
) -> Vec<ckb_types::packed::OutPoint> {
    store.simulation_indexed_funding_outpoints(channel)
}

/// Verify that the raw pending payment-hash secondary indexes match persisted channel states.
pub fn verify_payment_hash_index(store: &Store) -> Result<(), String> {
    store.simulation_verify_payment_hash_index()
}

/// Verify that every `ATTEMPT_CHANNEL_INDEX_PREFIX` row maps to an existing `Attempt`.
pub fn verify_attempt_channel_index(store: &Store) -> Result<(), String> {
    store.simulation_verify_attempt_channel_index()
}

/// Verify secondary-index bijections (channel immutable/pubkey/outpoint & watchtower preimage).
pub fn verify_store_index_bijections(store: &Store) -> Result<(), String> {
    store.simulation_verify_store_index_bijections()
}

/// Return whether `MarkSuppressionGuard` is currently active (driver/oracle reads).
pub(crate) fn is_marks_suppressed() -> bool {
    ENVIRONMENT.with_borrow(|environment| {
        environment
            .as_ref()
            .is_some_and(|env| env.marks_suppressed > 0)
    })
}

/// RAII guard stored in `PaymentActorState` so abrupt node crashes, panics, or `post_start`
/// failures always deregister the actor from `live_payment_actors`.
pub(crate) struct PaymentActorLifecycleGuard {
    actor: ActorId,
}

impl PaymentActorLifecycleGuard {
    pub(crate) fn start(actor: ActorId, session_key: PaymentSessionKey) -> Self {
        record_payment_actor_started(actor, session_key);
        Self { actor }
    }
}

impl Drop for PaymentActorLifecycleGuard {
    fn drop(&mut self) {
        record_payment_actor_stopped(self.actor);
    }
}

/// Record that a `PaymentActor` started for `session_key`.
pub fn record_payment_actor_started(actor: ActorId, session_key: PaymentSessionKey) {
    ENVIRONMENT.with_borrow_mut(|environment| {
        if let Some(env) = environment.as_mut() {
            env.live_payment_actors.insert(actor, session_key);
        }
    });
}

/// Record that a `PaymentActor` stopped.
pub fn record_payment_actor_stopped(actor: ActorId) {
    ENVIRONMENT.with_borrow_mut(|environment| {
        if let Some(env) = environment.as_mut() {
            env.live_payment_actors.remove(&actor);
        }
    });
}

/// Return all currently live `PaymentActor`s in deterministic `ActorId` order.
pub fn live_payment_actors() -> Vec<(ActorId, PaymentSessionKey)> {
    ENVIRONMENT.with_borrow(|environment| {
        environment
            .as_ref()
            .map(|env| {
                env.live_payment_actors
                    .iter()
                    .map(|(id, key)| (*id, *key))
                    .collect()
            })
            .unwrap_or_default()
    })
}

/// Record a full-table `get_channel_states(None)` scan attributed to the current Tokio task.
pub(crate) fn record_store_channel_scan() {
    let Some(task_id) = tokio::task::try_id() else {
        return;
    };
    ENVIRONMENT.with_borrow_mut(|environment| {
        if let Some(env) = environment.as_mut() {
            if env.marks_suppressed == 0 {
                if let Some((_, _, scans, _)) = env
                    .active_hot_path_tasks
                    .iter_mut()
                    .rev()
                    .find(|(tid, _, _, _)| *tid == task_id)
                {
                    *scans = scans.saturating_add(1);
                }
            }
        }
    });
}

/// Record a `get_channel_actor_state` read attributed to the current Tokio task.
pub(crate) fn record_store_channel_read() {
    let Some(task_id) = tokio::task::try_id() else {
        return;
    };
    ENVIRONMENT.with_borrow_mut(|environment| {
        if let Some(env) = environment.as_mut() {
            if env.marks_suppressed == 0 {
                if let Some((_, _, _, reads)) = env
                    .active_hot_path_tasks
                    .iter_mut()
                    .rev()
                    .find(|(tid, _, _, _)| *tid == task_id)
                {
                    *reads = reads.saturating_add(1);
                }
            }
        }
    });
}

/// RAII guard attributing per-task `(full_channel_scans, channel_actor_reads)` to a single
/// hot-path `ChannelActor` message, keyed by `tokio::task::try_id()` so concurrent tasks
/// across `.await` points never cross-attribute work.
pub struct HotPathChannelWorkGuard {
    task_id: Option<tokio::task::Id>,
}

impl HotPathChannelWorkGuard {
    /// Enter a hot-path channel work measurement scope for the current Tokio task.
    pub fn enter(label: Option<&'static str>) -> Self {
        let task_id = label.and_then(|label| {
            let tid = tokio::task::try_id()?;
            ENVIRONMENT.with_borrow_mut(|environment| {
                if let Some(env) = environment.as_mut() {
                    env.active_hot_path_tasks.push((tid, label, 0, 0));
                }
            });
            Some(tid)
        });
        Self { task_id }
    }
}

impl Drop for HotPathChannelWorkGuard {
    fn drop(&mut self) {
        let Some(tid) = self.task_id else {
            return;
        };
        ENVIRONMENT.with_borrow_mut(|environment| {
            let Some(env) = environment.as_mut() else {
                return;
            };
            if let Some(pos) = env
                .active_hot_path_tasks
                .iter()
                .rposition(|(id, _, _, _)| *id == tid)
            {
                let (_, label, scans, reads) = env.active_hot_path_tasks.remove(pos);
                if scans > 0 || reads > 0 {
                    let entry = env
                        .peak_hot_path_channel_work
                        .entry(label)
                        .or_insert((0, 0));
                    entry.0 = entry.0.max(scans);
                    entry.1 = entry.1.max(reads);
                }
            }
        });
    }
}

/// Snapshot peak `(full_channel_scans, channel_actor_reads)` observed per hot-path
/// `ChannelActor` message label.
pub fn peak_hot_path_channel_work() -> BTreeMap<&'static str, (u64, u64)> {
    ENVIRONMENT.with_borrow(|environment| {
        environment
            .as_ref()
            .map(|env| env.peak_hot_path_channel_work.clone())
            .unwrap_or_default()
    })
}

/// Classification of a confirmed `CommitmentLock` settlement spend for simulation oracles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SimSettlementTransition {
    /// Terminal balance sweep or final HTLC settlement leaving no successor `CommitmentLock`.
    Terminal,
    /// Valid non-terminal settlement advancing the `CommitmentLock` to `outputs[0]`.
    Successor,
    /// Revocation penalty spend.
    Revocation,
    /// Witness or successor layout violates `commitment-lock` rules.
    Invalid(&'static str),
}

/// Classify a `CommitmentLock` spend using production `classify_settlement_transition`.
pub fn classify_settlement_transition(
    input_output: &ckb_types::packed::CellOutput,
    input_output_data: &[u8],
    tx: &ckb_types::packed::Transaction,
    witness_index: usize,
) -> SimSettlementTransition {
    match crate::ckb::settlement::classify_settlement_transition(
        input_output,
        input_output_data,
        tx,
        witness_index,
    ) {
        crate::ckb::settlement::SettlementTransition::Terminal { .. } => {
            SimSettlementTransition::Terminal
        }
        crate::ckb::settlement::SettlementTransition::Successor { .. } => {
            SimSettlementTransition::Successor
        }
        crate::ckb::settlement::SettlementTransition::Revocation => {
            SimSettlementTransition::Revocation
        }
        crate::ckb::settlement::SettlementTransition::Invalid(reason) => {
            SimSettlementTransition::Invalid(reason)
        }
    }
}

/// Compute the production `2/3 * commitment_delay_epoch` TLC expiry safety delay in milliseconds.
pub fn tlc_expiry_delay(delay_epoch: &ckb_types::core::EpochNumberWithFraction) -> u64 {
    crate::fiber::channel::tlc_expiry_delay(delay_epoch)
}

/// Collect all persisted preimages in `store` (`PREIMAGE_PREFIX`, `WATCHTOWER_PREIMAGE_PREFIX`,
/// and `PaymentSession.payment_preimage()`).
pub fn all_stored_preimages(store: &Store) -> Vec<(Hash256, Hash256)> {
    store.simulation_all_stored_preimages()
}

/// Collect all persisted `ATTEMPT_CHANNEL_INDEX_PREFIX` `(session_key, attempt_id)` entries.
pub fn all_attempt_channel_index_entries(store: &Store) -> Vec<(PaymentSessionKey, u64)> {
    store.simulation_all_attempt_channel_index_entries()
}

/// RAII guard suppressing `sim_mark!` recording while harness/oracle code inspects production
/// stores so driver reads never inflate `prod:*` coverage marks.
pub struct MarkSuppressionGuard {
    active: bool,
}

impl MarkSuppressionGuard {
    /// Suppress `sim_mark!` recording until this guard is dropped.
    pub fn new() -> Self {
        let active = ENVIRONMENT.with_borrow_mut(|environment| {
            if let Some(env) = environment.as_mut() {
                env.marks_suppressed = env.marks_suppressed.saturating_add(1);
                true
            } else {
                false
            }
        });
        Self { active }
    }
}

impl Default for MarkSuppressionGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for MarkSuppressionGuard {
    fn drop(&mut self) {
        if self.active {
            ENVIRONMENT.with_borrow_mut(|environment| {
                if let Some(env) = environment.as_mut() {
                    env.marks_suppressed = env.marks_suppressed.saturating_sub(1);
                }
            });
        }
    }
}

/// Temporarily re-enable `sim_mark!` recording for the duration of `f` (used by `allow_faults_for_step`
/// while real simulated hosts execute inside `world.step()`, even though `Harness` holds a driver guard).
pub fn with_marks_enabled<R>(f: impl FnOnce() -> R) -> R {
    struct Restore(Option<u32>);
    impl Drop for Restore {
        fn drop(&mut self) {
            if let Some(prev) = self.0 {
                ENVIRONMENT.with_borrow_mut(|environment| {
                    if let Some(env) = environment.as_mut() {
                        env.marks_suppressed = prev;
                    }
                });
            }
        }
    }
    let prev = ENVIRONMENT.with_borrow_mut(|environment| {
        environment.as_mut().map(|env| {
            let old = env.marks_suppressed;
            env.marks_suppressed = 0;
            old
        })
    });
    let _restore = Restore(prev);
    f()
}

/// Record one execution of a production branch mark (`sim_mark!`).
/// No-op when called outside an active simulation run or while a [`MarkSuppressionGuard`] is held.
pub fn record_mark(name: &'static str) {
    ENVIRONMENT.with_borrow_mut(|environment| {
        if let Some(env) = environment.as_mut() {
            if env.marks_suppressed == 0 {
                let entry = env.marks.entry(name).or_insert(0);
                *entry = entry.saturating_add(1);
            }
        }
    });
}

/// Return the current hit count for production branch mark `name` in the active simulation.
pub fn mark_count(name: &str) -> u64 {
    ENVIRONMENT.with_borrow(|environment| {
        environment
            .as_ref()
            .and_then(|env| env.marks.get(name).copied())
            .unwrap_or(0)
    })
}

/// Snapshot all production branch mark counts recorded during the active simulation.
pub fn snapshot_marks() -> BTreeMap<&'static str, u64> {
    ENVIRONMENT.with_borrow(|environment| {
        environment
            .as_ref()
            .map(|env| env.marks.clone())
            .unwrap_or_default()
    })
}

/// Verify cross-prefix invariants across all persisted SQLite prefixes in `store`.
pub fn verify_all_store_invariants(store: &Store) -> Result<(), String> {
    store.simulation_verify_all_store_invariants()
}

/// Return a canonical blake2b digest of every persisted `(key, value)` row in `store`'s namespace.
pub fn canonical_kv_digest(store: &Store) -> String {
    store.simulation_canonical_kv_digest()
}

/// Return a logical view digest of `store` (decoded channels, sessions, attempts, invoices,
/// hold TLCs, watchtower channels) for crash-recovery equivalence checks.
pub fn store_logical_digest(store: &Store) -> String {
    store.simulation_store_logical_digest()
}

/// Return all persisted invoice statuses sorted by payment hash.
pub fn all_invoice_statuses(store: &Store) -> Vec<(Hash256, crate::invoice::CkbInvoiceStatus)> {
    store.simulation_all_invoice_statuses()
}

/// Return `(payment_hash, preimage)` pairs for invoices that are not `Paid` (unrevealed secrets).
pub fn unpaid_invoice_preimages(store: &Store) -> Vec<(Hash256, Hash256)> {
    store.simulation_unpaid_invoice_preimages()
}

/// One endpoint's durable balance change from fulfilling a TLC.
#[derive(Clone, Debug)]
pub struct TlcSettlement {
    /// Node applying the balance change.
    pub node: Pubkey,
    /// Channel on which the TLC was committed.
    pub channel: Hash256,
    /// TLC ID scoped to the channel and offering endpoint.
    pub id: u64,
    /// Whether this endpoint offered the TLC.
    pub offered: bool,
    /// Payment that owns this TLC.
    pub payment: Hash256,
    /// Value transferred on this hop.
    pub amount: u128,
    /// Payer's attempt ID on the first outgoing hop.
    pub attempt: Option<u64>,
    /// Previous channel and received TLC ID on a forwarding node.
    pub previous: Option<(Hash256, u64)>,
}

/// Start collecting durable TLC fulfillments for the current simulation run.
pub fn observe_tlc_settlements() {
    ENVIRONMENT.with_borrow_mut(|environment| {
        let environment = environment.as_mut().expect("active simulation");
        assert!(environment.settlements.is_none());
        environment.settlements = Some(Vec::new());
    });
}

/// Drain fulfillments observed since the previous call, in persistence order.
pub fn take_tlc_settlements() -> Vec<TlcSettlement> {
    with_settlements(std::mem::take).unwrap_or_default()
}

/// Recorded durable fulfillment of a received TLC `(channel, node, id)` for cross-hop relay
/// conservation checks (survives `take_tlc_settlements()` drains and TLC pruning).
#[derive(Clone, Debug)]
pub struct ReceivedTlcFulfillRecord {
    /// Payment hash of the fulfilled received TLC.
    pub payment_hash: Hash256,
    /// Amount of the fulfilled received TLC.
    pub amount: u128,
    /// Fulfilling preimage (always present when pruned via `RemoveTlcFulfill`).
    pub payment_preimage: Option<Hash256>,
}

/// Returns the recorded durable fulfillment metadata for a received TLC `(channel, node, id)`.
pub fn received_tlc_fulfill(
    channel: Hash256,
    node: Pubkey,
    id: u64,
) -> Option<ReceivedTlcFulfillRecord> {
    ENVIRONMENT.with_borrow(|environment| {
        environment
            .as_ref()
            .and_then(|env| env.received_settlements.get(&(channel, node, id)).cloned())
    })
}

/// Returns whether a received TLC `(channel, node, id)` was durably fulfilled at any point
/// during the current simulation run (survives `take_tlc_settlements()` drains and TLC pruning).
pub fn was_received_tlc_fulfilled(channel: Hash256, node: Pubkey, id: u64) -> bool {
    received_tlc_fulfill(channel, node, id).is_some()
}

/// Preserved CH-01 metadata for a final-hop received TLC that was fulfilled and subsequently
/// pruned from live `ChannelActorState::tlc_state`.
#[derive(Clone, Debug)]
pub struct PrunedReceivedFulfill {
    /// Channel on which the TLC was received.
    pub channel: Hash256,
    /// Received TLC ID.
    pub tlc_id: u64,
    /// TLC amount.
    pub amount: u128,
    /// Optional MPP declared total amount.
    pub total_amount: Option<u128>,
    /// Applied flags at the time of pruning (must include `AppliedFlags::ADD`).
    pub applied_flags: fiber_types::AppliedFlags,
    /// Funding UDT type script of the receiving channel (`None` for CKB).
    pub funding_udt_type_script: Option<ckb_types::packed::Script>,
    /// Hash algorithm of the received TLC.
    pub hash_algorithm: fiber_types::HashAlgorithm,
    /// Fulfilled payment preimage.
    pub payment_preimage: Hash256,
}

/// Returns all pruned final-hop fulfilled received TLCs recorded for `(node, payment)`
/// during the current simulation run.
pub fn pruned_final_received_fulfills(
    node: Pubkey,
    payment: Hash256,
) -> Vec<PrunedReceivedFulfill> {
    ENVIRONMENT.with_borrow(|environment| {
        environment
            .as_ref()
            .and_then(|env| env.pruned_final_received_fulfills.get(&(node, payment)))
            .map(|entries| entries.values().cloned().collect())
            .unwrap_or_default()
    })
}

/// Preserved metadata for a payer-originated offered TLC that was durably fulfilled and
/// subsequently pruned from live `ChannelActorState::tlc_state`.
#[derive(Clone, Debug)]
pub struct PrunedPayerOfferedFulfill {
    /// Channel on which the TLC was offered.
    pub channel: Hash256,
    /// Offered TLC ID.
    pub tlc_id: u64,
    /// Funding outpoint of the channel on which the TLC was offered.
    pub funding_outpoint: Option<ckb_types::packed::OutPoint>,
    /// Payer attempt ID.
    pub attempt_id: u64,
    /// TLC amount.
    pub amount: u128,
    /// Fulfilled payment preimage.
    pub payment_preimage: Hash256,
}

/// Returns all pruned payer-originated fulfilled offered TLCs recorded for `(node, payment)`
/// during the current simulation run.
pub fn pruned_payer_offered_fulfills(
    node: Pubkey,
    payment: Hash256,
) -> Vec<PrunedPayerOfferedFulfill> {
    ENVIRONMENT.with_borrow(|environment| {
        environment
            .as_ref()
            .and_then(|env| env.pruned_payer_offered_fulfills.get(&(node, payment)))
            .map(|entries| entries.values().cloned().collect())
            .unwrap_or_default()
    })
}

/// Preserved metadata for a relay-forwarded offered TLC that was durably fulfilled and
/// subsequently pruned from live `ChannelActorState::tlc_state`.
#[derive(Clone, Debug)]
pub struct PrunedRelayOfferedFulfill {
    /// Outgoing channel on which the forwarded TLC was offered.
    pub out_channel: Hash256,
    /// Outgoing offered TLC ID.
    pub out_tlc_id: u64,
    /// Outgoing offered TLC amount.
    pub out_amount: u128,
    /// Upstream channel on which the corresponding received TLC arrived.
    pub in_channel: Hash256,
    /// Upstream received TLC ID.
    pub in_tlc_id: u64,
    /// Payment hash shared between upstream and downstream legs.
    pub payment_hash: Hash256,
    /// Fulfilled payment preimage.
    pub payment_preimage: Hash256,
}

/// Returns all pruned relay-forwarded fulfilled offered TLCs recorded for `node`
/// during the current simulation run.
pub fn pruned_relay_offered_fulfills(node: Pubkey) -> Vec<PrunedRelayOfferedFulfill> {
    ENVIRONMENT.with_borrow(|environment| {
        environment
            .as_ref()
            .and_then(|env| env.pruned_relay_offered_fulfills.get(&node))
            .map(|entries| entries.values().cloned().collect())
            .unwrap_or_default()
    })
}

/// RAII guard staging MuSig2 partial-sign records until the channel state is durably persisted.
///
/// If a simulated disk fault panics `insert_channel_actor_state` before any state is persisted or
/// any message leaves volatile RAM, dropping the guard without committing discards the aborted
/// RAM-only signing attempt so post-restart recovery does not report a false nonce reuse.
pub struct Musig2PersistGuard {
    committed: bool,
}

impl Musig2PersistGuard {
    pub fn enter() -> Self {
        ENVIRONMENT.with_borrow_mut(|environment| {
            if let Some(env) = environment.as_mut() {
                env.musig2_staging_depth = env.musig2_staging_depth.saturating_add(1);
            }
        });
        Self { committed: false }
    }

    pub fn commit(mut self) {
        self.committed = true;
        ENVIRONMENT.with_borrow_mut(|environment| {
            if let Some(env) = environment.as_mut() {
                env.musig2_staging_depth = env.musig2_staging_depth.saturating_sub(1);
                if env.musig2_staging_depth == 0 {
                    let staged = std::mem::take(&mut env.musig2_staged_nonces);
                    for (pubnonce, context_digest) in staged {
                        if let Some(&previous) = env.musig2_nonces.get(&pubnonce) {
                            if previous != context_digest {
                                env.musig2_nonce_reuses
                                    .push((pubnonce, previous, context_digest));
                            }
                        } else {
                            env.musig2_nonces.insert(pubnonce, context_digest);
                        }
                    }
                }
            }
        });
    }
}

impl Drop for Musig2PersistGuard {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        ENVIRONMENT.with_borrow_mut(|environment| {
            if let Some(env) = environment.as_mut() {
                env.musig2_staging_depth = env.musig2_staging_depth.saturating_sub(1);
                if env.musig2_staging_depth == 0 {
                    env.musig2_staged_nonces.clear();
                }
            }
        });
    }
}

/// Record a production `musig2::sign_partial` invocation under simulation and flag any
/// reuse of the same public nonce with a conflicting signing context.
pub fn record_musig2_partial_sign(pubnonce: [u8; 66], context: &[u8]) {
    let context_digest = ckb_hash::blake2b_256(context);
    ENVIRONMENT.with_borrow_mut(|environment| {
        if let Some(env) = environment.as_mut() {
            if let Some(&previous) = env.musig2_nonces.get(&pubnonce) {
                if previous != context_digest {
                    env.musig2_nonce_reuses
                        .push((pubnonce, previous, context_digest));
                }
                return;
            }
            if env.musig2_staging_depth > 0 {
                if let Some(&(_, previous)) = env
                    .musig2_staged_nonces
                    .iter()
                    .find(|(nonce, _)| *nonce == pubnonce)
                {
                    if previous != context_digest {
                        env.musig2_nonce_reuses
                            .push((pubnonce, previous, context_digest));
                    }
                } else {
                    env.musig2_staged_nonces.push((pubnonce, context_digest));
                }
            } else {
                env.musig2_nonces.insert(pubnonce, context_digest);
            }
        }
    });
}

/// Returns any observed MuSig2 nonce reuse violations `(pubnonce, first_digest, second_digest)`.
pub fn musig2_nonce_reuses() -> Vec<([u8; 66], [u8; 32], [u8; 32])> {
    ENVIRONMENT.with_borrow(|environment| {
        environment
            .as_ref()
            .map(|env| env.musig2_nonce_reuses.clone())
            .unwrap_or_default()
    })
}

fn with_settlements<T>(f: impl FnOnce(&mut Vec<TlcSettlement>) -> T) -> Option<T> {
    ENVIRONMENT.with_borrow_mut(|environment| environment.as_mut()?.settlements.as_mut().map(f))
}

pub(crate) struct DiffedTlcSettlements {
    pub(crate) settlements: Vec<TlcSettlement>,
    pub(crate) received_fulfills: Vec<((Hash256, Pubkey, u64), ReceivedTlcFulfillRecord)>,
    pub(crate) pruned_final_received: Vec<(Pubkey, Hash256, PrunedReceivedFulfill)>,
    pub(crate) pruned_payer_offered: Vec<(Pubkey, Hash256, PrunedPayerOfferedFulfill)>,
    pub(crate) pruned_relay_offered: Vec<(Pubkey, PrunedRelayOfferedFulfill)>,
}

pub(crate) fn diff_tlc_settlements(
    previous: Option<&crate::fiber::channel::ChannelActorState>,
    next: &crate::fiber::channel::ChannelActorState,
) -> DiffedTlcSettlements {
    let Some(previous) = previous else {
        return DiffedTlcSettlements {
            settlements: Vec::new(),
            received_fulfills: Vec::new(),
            pruned_final_received: Vec::new(),
            pruned_payer_offered: Vec::new(),
            pruned_relay_offered: Vec::new(),
        };
    };
    let node = next.get_local_pubkey();
    let channel = next.id;
    let mut settlements = Vec::new();
    let mut received_fulfills = Vec::new();
    let mut pruned_final_received = Vec::new();
    let mut pruned_payer_offered = Vec::new();
    let mut pruned_relay_offered = Vec::new();
    for tlc in previous.tlc_state.all_tlcs().filter(|tlc| {
        matches!(
            tlc.removed_reason,
            Some(fiber_types::RemoveTlcReason::RemoveTlcFulfill(_))
        ) && next.tlc_state.get(&tlc.tlc_id).is_none()
    }) {
        if let Some(fiber_types::RemoveTlcReason::RemoveTlcFulfill(fulfill)) = &tlc.removed_reason {
            if !tlc.is_offered()
                && tlc.forwarding_tlc.is_none()
                && !previous.waiting_forward_tlc_tasks.contains_key(&tlc.tlc_id)
            {
                pruned_final_received.push((
                    node,
                    tlc.payment_hash,
                    PrunedReceivedFulfill {
                        channel,
                        tlc_id: tlc.id(),
                        amount: tlc.amount,
                        total_amount: tlc.total_amount,
                        applied_flags: tlc.applied_flags.clone(),
                        funding_udt_type_script: previous.funding_udt_type_script.clone(),
                        hash_algorithm: tlc.hash_algorithm,
                        payment_preimage: fulfill.payment_preimage,
                    },
                ));
            } else if tlc.is_offered() && tlc.forwarding_tlc.is_none() {
                if let Some(attempt_id) = tlc.attempt_id {
                    pruned_payer_offered.push((
                        node,
                        tlc.payment_hash,
                        PrunedPayerOfferedFulfill {
                            channel,
                            tlc_id: tlc.id(),
                            funding_outpoint: previous.get_funding_transaction_outpoint(),
                            attempt_id,
                            amount: tlc.amount,
                            payment_preimage: fulfill.payment_preimage,
                        },
                    ));
                }
            } else if tlc.is_offered() {
                if let Some((in_channel, in_tlc_id)) = tlc.forwarding_tlc {
                    pruned_relay_offered.push((
                        node,
                        PrunedRelayOfferedFulfill {
                            out_channel: channel,
                            out_tlc_id: tlc.id(),
                            out_amount: tlc.amount,
                            in_channel,
                            in_tlc_id,
                            payment_hash: tlc.payment_hash,
                            payment_preimage: fulfill.payment_preimage,
                        },
                    ));
                }
            }
        }
        if !tlc.is_offered() {
            let payment_preimage = match &tlc.removed_reason {
                Some(fiber_types::RemoveTlcReason::RemoveTlcFulfill(f)) => Some(f.payment_preimage),
                _ => None,
            };
            received_fulfills.push((
                (channel, node, tlc.id()),
                ReceivedTlcFulfillRecord {
                    payment_hash: tlc.payment_hash,
                    amount: tlc.amount,
                    payment_preimage,
                },
            ));
        }
        settlements.push(TlcSettlement {
            node,
            channel,
            id: tlc.id(),
            offered: tlc.is_offered(),
            payment: tlc.payment_hash,
            amount: tlc.amount,
            attempt: tlc.attempt_id,
            previous: tlc.forwarding_tlc,
        });
    }
    DiffedTlcSettlements {
        settlements,
        received_fulfills,
        pruned_final_received,
        pruned_payer_offered,
        pruned_relay_offered,
    }
}

pub(crate) fn publish_tlc_settlements(mut diff: DiffedTlcSettlements) {
    if !diff.settlements.is_empty()
        || !diff.received_fulfills.is_empty()
        || !diff.pruned_final_received.is_empty()
        || !diff.pruned_payer_offered.is_empty()
        || !diff.pruned_relay_offered.is_empty()
    {
        ENVIRONMENT.with_borrow_mut(|environment| {
            if let Some(env) = environment.as_mut() {
                for (key, rec) in diff.received_fulfills {
                    env.received_settlements.insert(key, rec);
                }
                for (node, payment, entry) in diff.pruned_final_received {
                    let key = (entry.channel, entry.tlc_id);
                    env.pruned_final_received_fulfills
                        .entry((node, payment))
                        .or_default()
                        .insert(key, entry);
                }
                for (node, payment, entry) in diff.pruned_payer_offered {
                    let key = (entry.channel, entry.tlc_id);
                    env.pruned_payer_offered_fulfills
                        .entry((node, payment))
                        .or_default()
                        .insert(key, entry);
                }
                for (node, entry) in diff.pruned_relay_offered {
                    let key = (entry.out_channel, entry.out_tlc_id);
                    env.pruned_relay_offered_fulfills
                        .entry(node)
                        .or_default()
                        .insert(key, entry);
                }
                if let Some(settlements) = env.settlements.as_mut() {
                    settlements.append(&mut diff.settlements);
                }
            }
        });
    }
}

struct MailboxRule {
    delay: Duration,
    hits: Rc<Cell<u64>>,
}

/// A per-message delay applied to one live simulated actor.
/// Dropping the handle clears the rule for subsequent messages.
pub struct MailboxDelay {
    actor: ActorId,
    hits: Rc<Cell<u64>>,
}

impl MailboxDelay {
    /// Number of messages that started waiting on this rule.
    pub fn hits(&self) -> u64 {
        self.hits.get()
    }
}

impl Drop for MailboxDelay {
    fn drop(&mut self) {
        ENVIRONMENT.with_borrow_mut(|environment| {
            if let Some(environment) = environment {
                environment.mailbox_delays.remove(&self.actor);
            }
        });
    }
}

/// Slow ordinary message handling for an exact Fiber actor in this simulation.
/// A replacement actor after a crash has a fresh mailbox and must be armed separately.
pub fn slow_mailbox(actor: &ActorCell, delay: Duration) -> MailboxDelay {
    assert!(!delay.is_zero(), "mailbox delay must be positive");
    let actor = actor.get_id();
    let hits = Rc::new(Cell::new(0));
    ENVIRONMENT.with_borrow_mut(|environment| {
        let delays = &mut environment
            .as_mut()
            .expect("active simulation")
            .mailbox_delays;
        assert!(!delays.contains_key(&actor), "mailbox delay already armed");
        delays.insert(
            actor,
            MailboxRule {
                delay,
                hits: hits.clone(),
            },
        );
    });
    MailboxDelay { actor, hits }
}

pub(crate) async fn before_actor_message(actor: ActorId) {
    let delay = ENVIRONMENT.with_borrow(|environment| {
        let rule = environment.as_ref()?.mailbox_delays.get(&actor)?;
        rule.hits.set(rule.hits.get() + 1);
        Some(rule.delay)
    });
    if let Some(delay) = delay {
        // The handler owns this message while subsequent sends queue up in Ractor.
        tokio::time::sleep(delay).await;
    }
}

/// Minimal fault-injection hook invoked before `MockCkbChainClient` requests.
#[async_trait::async_trait]
pub trait SimulatedChainClientHook: Send + Sync + std::fmt::Debug {
    /// Called before executing a simulated CKB client RPC request.
    async fn before_client_request(&self, request: &'static str) -> anyhow::Result<()>;

    /// Simulated indexer lag in blocks (0 = no lag).
    fn indexer_lag_blocks(&self) -> u64 {
        0
    }
}

/// An armed pause in the simulated channel or payment data plane.
pub struct CommitmentPause {
    signal: oneshot::Receiver<()>,
    reached: bool,
    _resume_on_drop: oneshot::Sender<()>,
}

impl CommitmentPause {
    /// Returns whether the channel actor has reached the pause.
    pub fn reached(&mut self) -> bool {
        self.reached |= self.signal.try_recv().is_ok();
        self.reached
    }
}

/// Pause one channel on one node at the durable commitment boundary.
/// Dropping the handle resumes the channel if its runtime is still running.
pub fn pause_before_commitment_ack(
    node: Pubkey,
    channel: Hash256,
    preceding_hits: usize,
) -> CommitmentPause {
    arm(
        PausePoint::CommitmentAck,
        Some(node),
        channel,
        preceding_hits,
    )
}

/// Pause a relay after it persists downstream fulfillment and before sending it upstream.
pub fn pause_before_forwarding_fulfill(
    node: Pubkey,
    downstream: Hash256,
    preceding_hits: usize,
) -> CommitmentPause {
    arm(
        PausePoint::ForwardFulfill,
        Some(node),
        downstream,
        preceding_hits,
    )
}

/// Pause after a payer channel persists a valid fulfillment and before waking its payment actor.
pub fn pause_after_channel_fulfill_persisted(
    node: Pubkey,
    channel: Hash256,
    preceding_hits: usize,
) -> CommitmentPause {
    arm(
        PausePoint::ChannelFulfillPersistedBeforePaymentNotify,
        Some(node),
        channel,
        preceding_hits,
    )
}

/// Pause after an attempt persists its fulfillment proof and before its aggregate session does.
pub fn pause_after_attempt_preimage_persisted(
    node: Pubkey,
    channel: Hash256,
    preceding_hits: usize,
) -> CommitmentPause {
    arm(
        PausePoint::AttemptPreimagePersistedBeforeSession,
        Some(node),
        channel,
        preceding_hits,
    )
}

/// Pause after payment success is durable and before acknowledging the channel removal outbox.
pub fn pause_after_payment_success_persisted(
    node: Pubkey,
    channel: Hash256,
    preceding_hits: usize,
) -> CommitmentPause {
    arm(
        PausePoint::PaymentSuccessPersistedBeforeRemoveAck,
        Some(node),
        channel,
        preceding_hits,
    )
}

/// Pause a funding channel after a resulting state is durably written.
pub fn pause_after_funding_state(
    node: Pubkey,
    channel: Hash256,
    preceding_hits: usize,
) -> CommitmentPause {
    arm(
        PausePoint::FundingPersisted,
        Some(node),
        channel,
        preceding_hits,
    )
}

/// Pause after a durable channel ID rewrite before notifying the network actor.
pub fn pause_after_channel_id_rewrite(
    node: Pubkey,
    old_id: Hash256,
    preceding_hits: usize,
) -> CommitmentPause {
    arm(
        PausePoint::ChannelIdRewritten,
        Some(node),
        old_id,
        preceding_hits,
    )
}

/// Pause after `receive_ack_v2` persists `removed_confirmed_at` and before relaying removal effects.
pub fn pause_after_remove_confirmed(
    node: Pubkey,
    channel: Hash256,
    preceding_hits: usize,
) -> CommitmentPause {
    arm(
        PausePoint::RemoveConfirmedBeforeRelay,
        Some(node),
        channel,
        preceding_hits,
    )
}

/// Pause after `receive_commitment_v2` persists a peer `RemoveTlcFail` and before sending ACK.
pub fn pause_after_peer_fail_recorded(
    node: Pubkey,
    channel: Hash256,
    preceding_hits: usize,
) -> CommitmentPause {
    arm(
        PausePoint::PeerFailRecordedBeforeAck,
        Some(node),
        channel,
        preceding_hits,
    )
}

/// Pause after `SettleTlcSet` marks an immediate invoice `Received` and before sending `RemoveTlc(Fulfill)`.
pub fn pause_after_invoice_marked_received(
    node: Pubkey,
    payment_hash: Hash256,
    preceding_hits: usize,
) -> CommitmentPause {
    arm(
        PausePoint::InvoiceMarkedReceived,
        Some(node),
        payment_hash,
        preceding_hits,
    )
}

/// Pause after `LspService` persists `begin_dispatch` (`Dispatching`) and before calling `DispatchBufferedTrampoline`.
pub fn pause_after_lsp_dispatching(
    node: Pubkey,
    payment_hash: Hash256,
    preceding_hits: usize,
) -> CommitmentPause {
    arm(
        PausePoint::LspDispatching,
        Some(node),
        payment_hash,
        preceding_hits,
    )
}

/// Pause after `LspDeliveryPort::decide_payment_outcome` persists `SettlingUpstream` and before sending `SettleLspPaymentOutcome`.
pub fn pause_before_lsp_settling_upstream(
    node: Pubkey,
    payment_hash: Hash256,
    preceding_hits: usize,
) -> CommitmentPause {
    arm(
        PausePoint::LspSettlingUpstream,
        Some(node),
        payment_hash,
        preceding_hits,
    )
}

/// Pause after `LspServiceMessage::RegisterInvoice` persists the LSP registration and before inserting the tenant invoice.
pub fn pause_after_lsp_invoice_registered(
    node: Pubkey,
    payment_hash: Hash256,
    preceding_hits: usize,
) -> CommitmentPause {
    arm(
        PausePoint::LspInvoiceRegistered,
        Some(node),
        payment_hash,
        preceding_hits,
    )
}

/// Pause a relay after it persists downstream TLC failure and before forwarding `RemoveTlc(Fail)` upstream.
pub fn pause_before_forwarding_fail(
    node: Pubkey,
    downstream: Hash256,
    preceding_hits: usize,
) -> CommitmentPause {
    arm(
        PausePoint::ForwardRemoveFail,
        Some(node),
        downstream,
        preceding_hits,
    )
}

/// Pause after `progress_close_v2` persists `ClosingSignedV2` and before sending it to the peer.
pub fn pause_after_closing_signed_persisted(
    node: Pubkey,
    channel: Hash256,
    preceding_hits: usize,
) -> CommitmentPause {
    arm(
        PausePoint::ClosingSignedPersisted,
        Some(node),
        channel,
        preceding_hits,
    )
}

/// Pause after `handle_commitment_signed_command` persists outgoing updates/CS and before sending them.
pub fn pause_after_commitment_signed_persisted(
    node: Pubkey,
    channel: Hash256,
    preceding_hits: usize,
) -> CommitmentPause {
    arm(
        PausePoint::CommitmentSignedPersisted,
        Some(node),
        channel,
        preceding_hits,
    )
}

/// Pause after force-close sends `ClosingTransactionPending` and before persisting `WAITING_COMMITMENT_CONFIRMATION`.
pub fn pause_after_force_close_broadcast(
    node: Pubkey,
    channel: Hash256,
    preceding_hits: usize,
) -> CommitmentPause {
    arm(
        PausePoint::ForceCloseBroadcastBeforePersist,
        Some(node),
        channel,
        preceding_hits,
    )
}

/// Pause after cooperative close persists `ShutdownV2` and before sending it to the peer.
pub fn pause_after_shutdown_persisted(
    node: Pubkey,
    channel: Hash256,
    preceding_hits: usize,
) -> CommitmentPause {
    arm(
        PausePoint::ShutdownPersistedBeforeSend,
        Some(node),
        channel,
        preceding_hits,
    )
}

/// Pause after cooperative close sends `ClosingTransactionPending` and before the actor returns.
pub fn pause_after_coop_close_broadcast(
    node: Pubkey,
    channel: Hash256,
    preceding_hits: usize,
) -> CommitmentPause {
    arm(
        PausePoint::CoopCloseBroadcastBeforePersist,
        Some(node),
        channel,
        preceding_hits,
    )
}

/// Pause after `on_peer_reconnected` rotates nonces and queues `ReestablishChannelV2`, before persisting state.
pub fn pause_after_reestablish_sent(
    node: Pubkey,
    channel: Hash256,
    preceding_hits: usize,
) -> CommitmentPause {
    arm(
        PausePoint::ReestablishBeforePersist,
        Some(node),
        channel,
        preceding_hits,
    )
}

/// Pause after `WatchtowerActor` broadcasts a revocation or settlement tx and before updating local tracking/backoff.
pub fn pause_after_watchtower_tx_sent(channel: Hash256, preceding_hits: usize) -> CommitmentPause {
    arm(PausePoint::WatchtowerTxSent, None, channel, preceding_hits)
}

/// Pause after `LspService` receives `Ok(())` from `DispatchBufferedTrampoline` and before persisting `InFlight`.
pub fn pause_after_lsp_dispatch_before_inflight(
    node: Pubkey,
    payment_hash: Hash256,
    preceding_hits: usize,
) -> CommitmentPause {
    arm(
        PausePoint::LspDispatchBeforeInFlight,
        Some(node),
        payment_hash,
        preceding_hits,
    )
}

/// Pause after `InvoiceRpcServerImpl::cancel_invoice` persists cancellation and before notifying `LspService`.
pub fn pause_after_invoice_cancelled_before_lsp_notify(
    node: Pubkey,
    payment_hash: Hash256,
    preceding_hits: usize,
) -> CommitmentPause {
    arm(
        PausePoint::InvoiceCancelledBeforeLspNotify,
        Some(node),
        payment_hash,
        preceding_hits,
    )
}

/// Pause after `SettleHoldTlcSet` persists invoice/hold transitions and before relaying `RemoveTlc(Fulfill)`.
pub fn pause_after_hold_tlc_settled_before_relay(
    node: Pubkey,
    payment_hash: Hash256,
    preceding_hits: usize,
) -> CommitmentPause {
    arm(
        PausePoint::HoldTlcSettledBeforeRelay,
        Some(node),
        payment_hash,
        preceding_hits,
    )
}

/// Pause after `OpenTenantChannel` persists the tenant opening record and before creating the outbound channel.
pub fn pause_after_tenant_opening_persisted(
    node: Pubkey,
    temp_channel_id: Hash256,
    preceding_hits: usize,
) -> CommitmentPause {
    arm(
        PausePoint::OpenTenantChannelSplitWrite,
        Some(node),
        temp_channel_id,
        preceding_hits,
    )
}

/// Pause after `handle_commitment_signed_v2` persists a committed inbound TLC and before applying its ADD.
pub fn pause_after_inbound_committed_before_apply_add(
    node: Pubkey,
    channel: Hash256,
    preceding_hits: usize,
) -> CommitmentPause {
    arm(
        PausePoint::InboundCommittedBeforeApplyAdd,
        Some(node),
        channel,
        preceding_hits,
    )
}

/// Pause after `on_channel_actor_stopped` deletes an aborted/abandoned channel's actor state and before
/// notifying watchtower observers (`ChannelFundingAborted` / `ChannelAbandon`).
pub fn pause_after_funding_abort_deleted_before_watchtower_notify(
    node: Pubkey,
    channel: Hash256,
    preceding_hits: usize,
) -> CommitmentPause {
    arm(
        PausePoint::FundingAbortDeletedBeforeWatchtowerNotify,
        Some(node),
        channel,
        preceding_hits,
    )
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum PausePoint {
    CommitmentAck,
    ForwardFulfill,
    ChannelFulfillPersistedBeforePaymentNotify,
    AttemptPreimagePersistedBeforeSession,
    PaymentSuccessPersistedBeforeRemoveAck,
    FundingPersisted,
    ChannelIdRewritten,
    RemoveConfirmedBeforeRelay,
    PeerFailRecordedBeforeAck,
    InvoiceMarkedReceived,
    LspDispatching,
    LspSettlingUpstream,
    LspInvoiceRegistered,
    ForwardRemoveFail,
    ClosingSignedPersisted,
    CommitmentSignedPersisted,
    ForceCloseBroadcastBeforePersist,
    ShutdownPersistedBeforeSend,
    CoopCloseBroadcastBeforePersist,
    ReestablishBeforePersist,
    WatchtowerTxSent,
    LspDispatchBeforeInFlight,
    InvoiceCancelledBeforeLspNotify,
    HoldTlcSettledBeforeRelay,
    OpenTenantChannelSplitWrite,
    InboundCommittedBeforeApplyAdd,
    FundingAbortDeletedBeforeWatchtowerNotify,
}

fn arm(
    point: PausePoint,
    node: Option<Pubkey>,
    channel: Hash256,
    preceding_hits: usize,
) -> CommitmentPause {
    let (reached, wait) = oneshot::channel();
    let (resume, paused) = oneshot::channel();
    ENVIRONMENT.with_borrow_mut(|environment| {
        let pauses = &mut environment.as_mut().expect("active simulation").pauses;
        let key = (point, node, channel);
        assert!(
            pauses
                .get(&key)
                .is_none_or(|pause| pause.reached.is_closed()),
            "commitment pause already armed"
        );
        pauses.insert(
            key,
            Pause {
                preceding_hits,
                reached,
                resume: paused,
            },
        );
    });
    CommitmentPause {
        signal: wait,
        reached: false,
        _resume_on_drop: resume,
    }
}

pub(crate) async fn after_commit_before_ack(node: Pubkey, channel: Hash256) {
    pause_at(PausePoint::CommitmentAck, Some(node), channel).await;
}

pub(crate) async fn before_forwarding_fulfill(node: Pubkey, channel: Hash256) {
    pause_at(PausePoint::ForwardFulfill, Some(node), channel).await;
}

pub(crate) async fn before_fiber_actor_message<S>(
    node: Pubkey,
    message: &crate::fiber::FiberActorMessage,
    store: &S,
) where
    S: crate::fiber::channel::ChannelActorStateStore + crate::fiber::graph::NetworkGraphStateStore,
{
    use crate::fiber::network::OnChainTlcRemoveCompletion;
    use crate::fiber::{FiberActorCommand, FiberActorMessage, NetworkServiceEvent};
    use fiber_types::{PaymentSessionKey, PaymentStatus, RemoveTlcReason};

    match message {
        FiberActorMessage::Command(FiberActorCommand::PaymentTlcUpdated(session_key)) => {
            for (_, channel_id, _) in store.get_channel_states(None) {
                let Some(channel) = store.get_channel_actor_state(&channel_id) else {
                    continue;
                };
                let has_fulfill = channel
                    .tlc_state
                    .offered_tlcs
                    .tlcs
                    .iter()
                    .chain(channel.session.remove_effects.iter().map(|(tlc, _)| tlc))
                    .any(|tlc| {
                        tlc.session_key() == *session_key
                            && tlc.attempt_id.is_some()
                            && tlc.forwarding_tlc.is_none()
                            && matches!(
                                tlc.removed_reason,
                                Some(RemoveTlcReason::RemoveTlcFulfill(_))
                            )
                    });
                if has_fulfill {
                    pause_at(
                        PausePoint::ChannelFulfillPersistedBeforePaymentNotify,
                        Some(node),
                        channel_id,
                    )
                    .await;
                }
            }
        }
        FiberActorMessage::Command(FiberActorCommand::OnChainTlcRemoveCompleted {
            downstream_channel_id,
            completion: OnChainTlcRemoveCompletion::Payer,
            payment_hash,
            ..
        }) if store.get_persisted_payment_status(PaymentSessionKey::from(*payment_hash))
            == Some(PaymentStatus::Success) =>
        {
            pause_at(
                PausePoint::PaymentSuccessPersistedBeforeRemoveAck,
                Some(node),
                *downstream_channel_id,
            )
            .await;
        }
        FiberActorMessage::Notification(
            NetworkServiceEvent::ChannelFundingAborted(channel_id)
            | NetworkServiceEvent::ChannelAbandon(channel_id),
        ) if store.get_channel_actor_state(channel_id).is_none() => {
            pause_at(
                PausePoint::FundingAbortDeletedBeforeWatchtowerNotify,
                Some(node),
                *channel_id,
            )
            .await;
        }
        _ => {}
    }
}

pub(crate) async fn before_channel_actor_message<S>(
    node: Pubkey,
    state: &crate::fiber::channel::ChannelActorState,
    message: &crate::fiber::channel::ChannelActorMessage,
    store: &S,
) where
    S: crate::fiber::channel::ChannelActorStateStore,
{
    use crate::fiber::channel::{ChannelActorMessage, ChannelCommand};
    use fiber_types::TLCId;

    if let ChannelActorMessage::Command(ChannelCommand::RemoveTlc(cmd, _)) = message {
        if let Some(tlc) = state.get_received_tlc(TLCId::Received(cmd.id)) {
            let is_held = store
                .get_payment_hold_tlcs(tlc.payment_hash)
                .iter()
                .any(|hold| hold.channel_id == state.id && hold.tlc_id == cmd.id);
            if is_held {
                pause_at(
                    PausePoint::HoldTlcSettledBeforeRelay,
                    Some(node),
                    tlc.payment_hash,
                )
                .await;
            }
        }
    }
}

pub(crate) async fn after_attempt_preimage_persisted(node: Pubkey, channel: Hash256) {
    pause_at(
        PausePoint::AttemptPreimagePersistedBeforeSession,
        Some(node),
        channel,
    )
    .await;
}

pub(crate) async fn after_funding_state(node: Pubkey, channel: Hash256) {
    pause_at(PausePoint::FundingPersisted, Some(node), channel).await;
}

pub(crate) async fn after_channel_id_rewrite(node: Pubkey, old_id: Hash256) {
    pause_at(PausePoint::ChannelIdRewritten, Some(node), old_id).await;
}

pub(crate) async fn after_remove_confirmed_before_relay(node: Pubkey, channel: Hash256) {
    pause_at(PausePoint::RemoveConfirmedBeforeRelay, Some(node), channel).await;
}

pub(crate) async fn after_peer_fail_recorded(node: Pubkey, channel: Hash256) {
    pause_at(PausePoint::PeerFailRecordedBeforeAck, Some(node), channel).await;
}

pub(crate) async fn after_invoice_marked_received(node: Pubkey, payment_hash: Hash256) {
    pause_at(PausePoint::InvoiceMarkedReceived, Some(node), payment_hash).await;
}

#[cfg(feature = "lsp")]
pub(crate) async fn after_lsp_dispatching(node: Pubkey, payment_hash: Hash256) {
    pause_at(PausePoint::LspDispatching, Some(node), payment_hash).await;
}

pub(crate) async fn before_lsp_settling_upstream(node: Pubkey, payment_hash: Hash256) {
    pause_at(PausePoint::LspSettlingUpstream, Some(node), payment_hash).await;
}

#[cfg(feature = "lsp")]
pub(crate) async fn after_lsp_invoice_registered(node: Pubkey, payment_hash: Hash256) {
    pause_at(PausePoint::LspInvoiceRegistered, Some(node), payment_hash).await;
}

pub(crate) async fn before_forwarding_fail(node: Pubkey, channel: Hash256) {
    pause_at(PausePoint::ForwardRemoveFail, Some(node), channel).await;
}

pub(crate) async fn after_closing_signed_persisted(node: Pubkey, channel: Hash256) {
    pause_at(PausePoint::ClosingSignedPersisted, Some(node), channel).await;
}

pub(crate) async fn after_commitment_signed_persisted(node: Pubkey, channel: Hash256) {
    pause_at(PausePoint::CommitmentSignedPersisted, Some(node), channel).await;
}

pub(crate) async fn after_force_close_broadcast(node: Pubkey, channel: Hash256) {
    pause_at(
        PausePoint::ForceCloseBroadcastBeforePersist,
        Some(node),
        channel,
    )
    .await;
}

pub(crate) async fn after_shutdown_persisted(node: Pubkey, channel: Hash256) {
    pause_at(PausePoint::ShutdownPersistedBeforeSend, Some(node), channel).await;
}

pub(crate) async fn after_coop_close_broadcast(node: Pubkey, channel: Hash256) {
    pause_at(
        PausePoint::CoopCloseBroadcastBeforePersist,
        Some(node),
        channel,
    )
    .await;
}

pub(crate) async fn after_reestablish_sent(node: Pubkey, channel: Hash256) {
    pause_at(PausePoint::ReestablishBeforePersist, Some(node), channel).await;
}

#[cfg(feature = "watchtower")]
pub(crate) async fn after_watchtower_tx_sent(channel: Hash256) {
    pause_at(PausePoint::WatchtowerTxSent, None, channel).await;
}

#[cfg(feature = "lsp")]
pub(crate) async fn after_lsp_dispatch_before_inflight(node: Pubkey, payment_hash: Hash256) {
    pause_at(
        PausePoint::LspDispatchBeforeInFlight,
        Some(node),
        payment_hash,
    )
    .await;
}

#[cfg(feature = "lsp")]
pub(crate) async fn after_invoice_cancelled_before_lsp_notify(node: Pubkey, payment_hash: Hash256) {
    pause_at(
        PausePoint::InvoiceCancelledBeforeLspNotify,
        Some(node),
        payment_hash,
    )
    .await;
}

pub(crate) async fn after_tenant_opening_persisted(node: Pubkey, temp_channel_id: Hash256) {
    pause_at(
        PausePoint::OpenTenantChannelSplitWrite,
        Some(node),
        temp_channel_id,
    )
    .await;
}

pub(crate) async fn after_inbound_committed_before_apply_add(node: Pubkey, channel: Hash256) {
    pause_at(
        PausePoint::InboundCommittedBeforeApplyAdd,
        Some(node),
        channel,
    )
    .await;
}

async fn pause_at(point: PausePoint, node: Option<Pubkey>, channel: Hash256) {
    let pause = ENVIRONMENT.with_borrow_mut(|environment| {
        let pauses = &mut environment.as_mut()?.pauses;
        let key = (point, node, channel);
        let pause = pauses.get_mut(&key)?;
        if pause.reached.is_closed() {
            pauses.remove(&key);
            return None;
        }
        if pause.preceding_hits > 0 {
            pause.preceding_hits -= 1;
            return None;
        }
        pauses.remove(&key)
    });
    if let Some(pause) = pause {
        let _ = pause.reached.send(());
        let _ = pause.resume.await;
    }
}

pub use crate::fiber::gossip::{
    GossipConfig, GossipService, SimulatedGossipHandle, SimulatedGossipTransport,
};
pub use crate::fiber::types::{GetBroadcastMessagesResult, GossipMessage};
pub use crate::signing::SigningEvents;
pub use futures::channel::mpsc as futures_mpsc;
pub use lightning_invoice::Bolt11Invoice;
pub use lnd_grpc_tonic_client::{
    invoicesrpc as lnd_invoicesrpc, lnrpc as lnd_lnrpc, routerrpc as lnd_routerrpc,
};
pub use tentacle::{service::SessionType as TentacleSessionType, SessionId as TentacleSessionId};
pub use tokio_util::{sync::CancellationToken, task::TaskTracker};
pub use tonic;

/// Build a deterministically signed BOLT11 hold invoice for simulated LND backends.
pub fn build_simulated_bolt11_invoice(
    currency: crate::invoice::Currency,
    payment_hash: Hash256,
    value_msat: u64,
    cltv_expiry: u64,
    expiry_secs: u64,
    timestamp_secs: u64,
) -> String {
    use bitcoin::hashes::Hash as _;
    use lightning_invoice::{Currency as LnCurrency, InvoiceBuilder as LnInvoiceBuilder};

    let ln_currency = match currency {
        crate::invoice::Currency::Fibb => LnCurrency::Bitcoin,
        crate::invoice::Currency::Fibt => LnCurrency::BitcoinTestnet,
        crate::invoice::Currency::Fibd => LnCurrency::Regtest,
    };
    let secp = bitcoin::secp256k1::Secp256k1::new();
    let private_key =
        bitcoin::secp256k1::SecretKey::from_slice(&[0x44u8; 32]).expect("valid lnd key");
    let hash =
        bitcoin::hashes::sha256::Hash::from_slice(payment_hash.as_ref()).expect("32-byte hash");
    LnInvoiceBuilder::new(ln_currency)
        .description("sim CCH hold invoice".to_string())
        .payment_hash(hash)
        .payment_secret(lightning_invoice::PaymentSecret([0x45u8; 32]))
        .duration_since_epoch(std::time::Duration::from_secs(timestamp_secs))
        .min_final_cltv_expiry_delta(cltv_expiry)
        .expiry_time(std::time::Duration::from_secs(expiry_secs))
        .amount_milli_satoshis(value_msat)
        .build_signed(|digest| secp.sign_ecdsa_recoverable(digest, &private_key))
        .expect("signed simulated BOLT11 invoice")
        .to_string()
}

/// Return the number of funding cells still held in `ckb::held_cells`.
pub fn held_funding_cells_count() -> usize {
    crate::ckb::held_cells::held_funding_count()
}

/// Return all funding cell outpoints currently held in `ckb::held_cells`.
pub fn held_funding_cell_outpoints() -> Vec<ckb_types::packed::OutPoint> {
    crate::ckb::held_cells::held_funding_outpoints()
}

/// Clear held cell reservations owned by a crashed simulated host runtime.
pub fn clear_held_cells_for_runtime_id(runtime_id: tokio::runtime::Id) {
    crate::ckb::held_cells::clear_for_runtime_id(runtime_id);
}

/// Extract `(preimage, payment_amount, htlc_expiry)` entries unlocked in the commitment-input
/// Fiber settlement witness of a confirmed transaction.
pub fn extract_settlement_witness_preimages(
    tx: &ckb_types::core::TransactionView,
    commitment_input_idx: usize,
) -> Vec<(Hash256, u128, u64)> {
    use crate::ckb::settlement::SettlementWitness;
    use crate::fiber::channel::XUDT_COMPATIBLE_WITNESS;
    let mut preimages = Vec::new();
    if let Some(witness) = tx.witnesses().get(commitment_input_idx) {
        let raw = witness.raw_data();
        if raw.len() > 18 && raw[0..16] == XUDT_COMPATIBLE_WITNESS {
            if let Some(sw) = SettlementWitness::build_from_witness(&raw[16..]) {
                for unlock in sw.unlocks {
                    if let Some(preimage) = unlock.preimage {
                        if let Some(htlc) = sw.pending_htlcs.get(unlock.unlock_type as usize) {
                            preimages.push((preimage, htlc.payment_amount, htlc.htlc_expiry));
                        }
                    }
                }
            }
        }
    }
    preimages
}
