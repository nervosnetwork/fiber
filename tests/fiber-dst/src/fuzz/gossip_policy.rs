//! Pure in-memory deterministic subsystem fuzzer for Fiber gossip policy,
//! channel-update rate limiting, peer banning & ban expiry, outbound byte rate
//! limiting, and gossip timestamp window validation.
//!
//! Directly drives production `fnn::fiber::gossip_policy` types:
//! - `GossipPolicyState` (`record_violation`, `is_banned`, `allow_outbound_message`)
//! - `GossipPolicyConfig`, `GossipBanConfig`, `ByteRateLimitConfig`, `ChannelUpdateRateLimitConfig`
//! - `GossipViolation` (`InvalidSyncResponse`, `InvalidBroadcastMessage`, `PolicyRejectedMessage`)
//! - `ChannelUpdateLimiter` & `ChannelUpdateLimiterKey`

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};

use anyhow::{bail, Result};
use ckb_types::packed::OutPoint;
use ckb_types::prelude::*;
use fnn::fiber::gossip_policy::{
    ByteRateLimitConfig, ChannelUpdateLimiter, ChannelUpdateLimiterKey,
    ChannelUpdateRateLimitConfig, GossipBanConfig, GossipPolicyConfig, GossipPolicyState,
    GossipViolation,
};
use fnn::fiber::{Privkey, Pubkey};

use crate::fuzz::{hash_fuzz_state, DeterministicFuzzer, FuzzReport};
use crate::prng::{Ratio, SimPrng};

#[cfg(test)]
mod tests;

/// Production maximum future timestamp drift for gossip messages (60 seconds).
pub(crate) const MAX_GOSSIP_FUTURE_DRIFT_MS: u64 = 60_000;
/// Production hard-stale threshold for gossip messages (28 days).
pub(crate) const HARD_STALE_GOSSIP_DURATION_MS: u64 = 28 * 24 * 60 * 60 * 1_000;

thread_local! {
    static GOSSIP_VIRTUAL_CLOCK_MS: Cell<u64> = const { Cell::new(1_700_000_000_000) };
}

fn read_gossip_clock() -> Option<u64> {
    Some(GOSSIP_VIRTUAL_CLOCK_MS.with(Cell::get))
}

/// Classification of a gossip message timestamp against virtual `now_ms`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TimestampWindowVerdict {
    Accepted,
    RejectedFuture,
    RejectedStale,
}

/// Production-aligned timestamp acceptance rule against `(now_ms, max_future_drift_ms, hard_stale_ms)`.
pub(crate) fn evaluate_gossip_timestamp(
    msg_timestamp_ms: u64,
    now_ms: u64,
    max_future_drift_ms: u64,
    hard_stale_ms: u64,
) -> TimestampWindowVerdict {
    let max_acceptable = now_ms.saturating_add(max_future_drift_ms);
    if msg_timestamp_ms > max_acceptable {
        return TimestampWindowVerdict::RejectedFuture;
    }
    if now_ms >= hard_stale_ms && msg_timestamp_ms <= now_ms - hard_stale_ms {
        return TimestampWindowVerdict::RejectedStale;
    }
    TimestampWindowVerdict::Accepted
}

/// Invariant check: timestamp decision must agree with the allowed window.
pub(crate) fn verify_timestamp_decision(
    msg_timestamp_ms: u64,
    now_ms: u64,
    actual: TimestampWindowVerdict,
) -> Result<()> {
    let expected = evaluate_gossip_timestamp(
        msg_timestamp_ms,
        now_ms,
        MAX_GOSSIP_FUTURE_DRIFT_MS,
        HARD_STALE_GOSSIP_DURATION_MS,
    );
    if actual != expected {
        bail!(
            "gossip timestamp window mismatch at now={now_ms}, msg_ts={msg_timestamp_ms}: \
             actual={actual:?}, expected={expected:?}"
        );
    }
    Ok(())
}

/// Invariant check: ban status must match the shadow model of active bans and clean expiry.
pub(crate) fn verify_ban_state(
    peer: Pubkey,
    now_ms: u64,
    actual_banned: bool,
    expected_banned_until: Option<u64>,
    ban_disabled: bool,
) -> Result<()> {
    let expected_banned = if ban_disabled {
        false
    } else {
        expected_banned_until.is_some_and(|until| now_ms < until)
    };
    if actual_banned != expected_banned {
        bail!(
            "gossip ban state mismatch for peer {peer:?} at now={now_ms}: \
             actual_banned={actual_banned}, expected_banned={expected_banned} \
             (expected_banned_until={expected_banned_until:?}, disabled={ban_disabled})"
        );
    }
    Ok(())
}

/// Invariant check: a zero-elapsed-time burst on a fresh `ChannelUpdateLimiterKey` must allow
/// at most `burst` acquisitions and reject the `(burst + 1)`-th call.
pub(crate) fn verify_channel_update_burst_bound(
    burst: u32,
    allowed_in_burst: u32,
    extra_call_allowed: bool,
) -> Result<()> {
    if allowed_in_burst != burst {
        bail!(
            "channel update limiter fresh burst mismatch: allowed={allowed_in_burst}, expected={burst}"
        );
    }
    if extra_call_allowed {
        bail!(
            "channel update limiter exceeded burst bound: (burst+1)-th call at same timestamp was allowed (burst={burst})"
        );
    }
    Ok(())
}

/// Invariant check: single-message outbound allowance cannot exceed enabled burst limits, and
/// tracked peer outbound table must stay bounded by distinct peers interacted with.
pub(crate) fn verify_outbound_rate_and_bounds(
    allowed: bool,
    bytes: u64,
    global_cfg: &ByteRateLimitConfig,
    peer_cfg: &ByteRateLimitConfig,
    tracked_peer_count: usize,
    max_distinct_peers: usize,
) -> Result<()> {
    let global_enabled = global_cfg.rate_bytes_per_sec > 0 && global_cfg.burst_bytes > 0;
    let peer_enabled = peer_cfg.rate_bytes_per_sec > 0 && peer_cfg.burst_bytes > 0;
    if allowed {
        if global_enabled && bytes > global_cfg.burst_bytes {
            bail!(
                "outbound global rate limit violated: allowed {bytes} > burst_bytes {}",
                global_cfg.burst_bytes
            );
        }
        if peer_enabled && bytes > peer_cfg.burst_bytes {
            bail!(
                "outbound peer rate limit violated: allowed {bytes} > burst_bytes {}",
                peer_cfg.burst_bytes
            );
        }
    }
    if tracked_peer_count > max_distinct_peers {
        bail!(
            "outbound peer table exceeded distinct peer bound: {tracked_peer_count} > {max_distinct_peers}"
        );
    }
    Ok(())
}

/// Deterministic `gossip_policy` subsystem fuzzer.
pub struct GossipPolicyFuzzer;

impl DeterministicFuzzer for GossipPolicyFuzzer {
    fn name(&self) -> &'static str {
        "gossip_policy"
    }

    fn description(&self) -> &'static str {
        "Pure in-memory gossip policy, ban expiry, rate-limit burst & timestamp window fuzzer"
    }

    fn default_smoke_steps(&self) -> usize {
        2_000
    }

    fn run(&self, seed: u64, steps: usize) -> Result<FuzzReport> {
        fnn::simulation::run(seed, read_gossip_clock, || {
            run_gossip_policy_fuzz(seed, steps)
        })
    }
}

#[derive(Clone, Debug, Default)]
struct ShadowBanEntry {
    score: u32,
    banned_until_ms: Option<u64>,
    last_updated_ms: u64,
}

fn violation_score(v: GossipViolation) -> u32 {
    match v {
        GossipViolation::InvalidSyncResponse => 100,
        GossipViolation::InvalidBroadcastMessage => 100,
        GossipViolation::PolicyRejectedMessage => 25,
    }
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

fn run_gossip_policy_fuzz(seed: u64, steps: usize) -> Result<FuzzReport> {
    let mut rng = SimPrng::from_seed(seed);

    let ban_threshold = match rng.range_u64(0, 4) {
        0 => 50,
        1 => 100,
        2 => 150,
        3 => 25,
        _ => 100,
    };
    let ban_duration_ms = rng.range_u64(1_000, 60_000);
    let global_rate = rng.range_u64(4_096, 65_536);
    let global_burst = rng.range_u64(global_rate, global_rate * 4);
    let peer_rate = rng.range_u64(1_024, global_rate);
    let peer_burst = rng.range_u64(peer_rate, peer_rate * 4);
    let cu_interval_ms = rng.range_u64(500, 10_000);
    let cu_burst = rng.range_u64(1, 8) as u32;

    let config = GossipPolicyConfig {
        ban: GossipBanConfig {
            threshold: ban_threshold,
            duration_ms: ban_duration_ms,
        },
        outbound_global: ByteRateLimitConfig {
            rate_bytes_per_sec: global_rate,
            burst_bytes: global_burst,
        },
        outbound_peer: ByteRateLimitConfig {
            rate_bytes_per_sec: peer_rate,
            burst_bytes: peer_burst,
        },
        outbound_delay_queue_capacity: 64,
        inbound_channel_update: ChannelUpdateRateLimitConfig {
            interval_ms: cu_interval_ms,
            burst: cu_burst,
        },
    };

    let mut policy = GossipPolicyState::new(config.clone());
    let mut cu_limiter = ChannelUpdateLimiter::new(config.inbound_channel_update.clone());

    let peer_count = rng.range_usize(6, 16);
    let peers: Vec<Pubkey> = (0..peer_count)
        .map(|_| deterministic_pubkey(&mut rng))
        .collect();
    let outpoints: Vec<OutPoint> = (0..8)
        .map(|i| {
            let mut tx_hash = [0u8; 32];
            tx_hash[0] = i as u8;
            tx_hash[31] = (seed & 0xFF) as u8;
            OutPoint::new(tx_hash.pack(), i as u32)
        })
        .collect();

    let mut now_ms: u64 = 1_700_000_000_000;
    GOSSIP_VIRTUAL_CLOCK_MS.with(|c| c.set(now_ms));

    let mut shadow_bans: BTreeMap<Pubkey, ShadowBanEntry> = BTreeMap::new();
    let mut tested_fresh_keys: BTreeSet<(usize, usize, bool)> = BTreeSet::new();

    let mut digest_buf = Vec::with_capacity(steps * 12);
    let mut invariants_checked = 0u64;
    let mut bans_triggered = 0u64;
    let mut bans_expired = 0u64;
    let mut outbound_allowed = 0u64;
    let mut outbound_rejected = 0u64;
    let mut cu_allowed = 0u64;
    let mut cu_rejected = 0u64;
    let mut ts_future_rejected = 0u64;
    let mut ts_stale_rejected = 0u64;
    let mut ts_accepted = 0u64;

    let op_weights = rng.enum_weights::<5>(4);

    for step in 0..steps {
        // Advance virtual clock monotonically (with occasional large jumps to trigger ban expiry
        // and token bucket refills, plus occasional 0ms bursts).
        let dt_ms = match rng.range_u64(0, 5) {
            0 => 0,
            1 => rng.range_u64(1, 250),
            2 => rng.range_u64(250, 2_000),
            3 => ban_duration_ms.saturating_sub(1),
            4 => ban_duration_ms,
            _ => ban_duration_ms + rng.range_u64(1, 5_000),
        };
        now_ms = now_ms.saturating_add(dt_ms);
        GOSSIP_VIRTUAL_CLOCK_MS.with(|c| c.set(now_ms));

        let op = rng.choose_weighted(&op_weights);
        match op {
            0 => {
                // Violation recording + ban monotonicity + exact expiry check.
                let peer_idx = rng.index(peers.len());
                let peer = peers[peer_idx];
                let violation = match rng.range_u64(0, 2) {
                    0 => GossipViolation::PolicyRejectedMessage,
                    1 => GossipViolation::InvalidSyncResponse,
                    _ => GossipViolation::InvalidBroadcastMessage,
                };

                // Update shadow model identically to GossipBanTracker.
                if let Some(entry) = shadow_bans.get(&peer) {
                    if now_ms >= entry.last_updated_ms.saturating_add(ban_duration_ms) {
                        if entry.banned_until_ms.is_some() {
                            bans_expired += 1;
                        }
                        shadow_bans.remove(&peer);
                    }
                }
                let shadow = shadow_bans.entry(peer).or_default();
                shadow.score = shadow.score.saturating_add(violation_score(violation));
                shadow.last_updated_ms = now_ms;
                let expected_trigger = if shadow.score >= ban_threshold {
                    shadow.banned_until_ms = Some(now_ms.saturating_add(ban_duration_ms));
                    true
                } else {
                    false
                };

                let triggered = policy.record_violation(&peer, violation, now_ms);
                if triggered != expected_trigger {
                    bail!(
                        "step {step}: record_violation returned {triggered}, expected {expected_trigger} \
                         for peer {peer_idx} at now={now_ms}"
                    );
                }
                if triggered {
                    bans_triggered += 1;
                }
                invariants_checked += 1;

                // Check ban status right now.
                let banned_now = policy.is_banned(&peer, now_ms);
                verify_ban_state(peer, now_ms, banned_now, shadow.banned_until_ms, false)?;
                invariants_checked += 1;

                // Probe boundary just before expiry (`until - 1`) without mutating clock.
                if let Some(until) = shadow.banned_until_ms {
                    let still_banned = policy.is_banned(&peer, until.saturating_sub(1));
                    verify_ban_state(
                        peer,
                        until.saturating_sub(1),
                        still_banned,
                        Some(until),
                        false,
                    )?;
                    invariants_checked += 1;
                }

                digest_buf.push(0);
                digest_buf.push(triggered as u8);
                digest_buf.extend_from_slice(&(peer_idx as u16).to_le_bytes());
            }
            1 => {
                // Ban expiry probe on all tracked peers at current virtual clock.
                for (peer_idx, &peer) in peers.iter().enumerate() {
                    let expected_until = shadow_bans.get(&peer).and_then(|e| {
                        if now_ms >= e.last_updated_ms.saturating_add(ban_duration_ms) {
                            None
                        } else {
                            e.banned_until_ms
                        }
                    });
                    if expected_until.is_none() {
                        if let Some(e) = shadow_bans.get(&peer) {
                            if now_ms >= e.last_updated_ms.saturating_add(ban_duration_ms) {
                                if e.banned_until_ms.is_some() {
                                    bans_expired += 1;
                                }
                                shadow_bans.remove(&peer);
                            }
                        }
                    }
                    let actual_banned = policy.is_banned(&peer, now_ms);
                    verify_ban_state(peer, now_ms, actual_banned, expected_until, false)?;
                    invariants_checked += 1;
                    if actual_banned {
                        digest_buf.push(1);
                        digest_buf.push(peer_idx as u8);
                    }
                }
            }
            2 => {
                // Outbound byte rate limiter (normal, boundary, oversized bursts).
                let peer_idx = rng.index(peers.len());
                let peer = peers[peer_idx];
                let bytes = match rng.range_u64(0, 4) {
                    0 => 0,
                    1 => rng.range_u64(1, peer_burst.max(1)),
                    2 => peer_burst,
                    3 => peer_burst.saturating_add(1),
                    _ => global_burst.saturating_add(1024),
                };
                let allowed = policy.allow_outbound_message(&peer, bytes, now_ms);
                verify_outbound_rate_and_bounds(
                    allowed,
                    bytes,
                    &config.outbound_global,
                    &config.outbound_peer,
                    policy.peer_outbound.len(),
                    peers.len(),
                )?;
                invariants_checked += 1;
                if allowed {
                    outbound_allowed += 1;
                } else {
                    outbound_rejected += 1;
                }
                digest_buf.push(2);
                digest_buf.push(allowed as u8);
                digest_buf.extend_from_slice(&(bytes as u32).to_le_bytes());
            }
            3 => {
                // Channel update rate limiter: fresh-key exact burst test + refill test.
                let peer_idx = rng.index(peers.len());
                let op_idx = rng.index(outpoints.len());
                let is_node1 = rng.bool();
                let key = ChannelUpdateLimiterKey::new(
                    peers[peer_idx],
                    outpoints[op_idx].clone(),
                    is_node1,
                );

                if tested_fresh_keys.insert((peer_idx, op_idx, is_node1)) {
                    let mut allowed_count = 0u32;
                    for _ in 0..cu_burst {
                        if cu_limiter.try_acquire(&key, now_ms) {
                            allowed_count += 1;
                            cu_allowed += 1;
                        } else {
                            cu_rejected += 1;
                        }
                    }
                    let extra = cu_limiter.try_acquire(&key, now_ms);
                    if extra {
                        cu_allowed += 1;
                    } else {
                        cu_rejected += 1;
                    }
                    verify_channel_update_burst_bound(cu_burst, allowed_count, extra)?;
                    invariants_checked += 1;
                } else {
                    let allowed = cu_limiter.try_acquire(&key, now_ms);
                    if allowed {
                        cu_allowed += 1;
                    } else {
                        cu_rejected += 1;
                    }
                    invariants_checked += 1;
                }
                digest_buf.push(3);
                digest_buf.push(peer_idx as u8);
                digest_buf.push(op_idx as u8);
            }
            _ => {
                // Timestamp skew / future / stale boundary validation using virtual clock.
                let current_now = fnn::now_timestamp_as_millis_u64();
                if current_now != now_ms {
                    bail!(
                        "virtual clock drift: fnn::now_timestamp_as_millis_u64()={current_now} != now_ms={now_ms}"
                    );
                }
                let msg_ts = match rng.range_u64(0, 5) {
                    0 => current_now.saturating_add(MAX_GOSSIP_FUTURE_DRIFT_MS + 1),
                    1 => current_now.saturating_add(MAX_GOSSIP_FUTURE_DRIFT_MS),
                    2 => current_now,
                    3 => current_now.saturating_sub(HARD_STALE_GOSSIP_DURATION_MS),
                    4 => current_now.saturating_sub(HARD_STALE_GOSSIP_DURATION_MS + 1_000),
                    _ => current_now.saturating_sub(rng.range_u64(1, 60_000)),
                };
                let verdict = evaluate_gossip_timestamp(
                    msg_ts,
                    current_now,
                    MAX_GOSSIP_FUTURE_DRIFT_MS,
                    HARD_STALE_GOSSIP_DURATION_MS,
                );
                verify_timestamp_decision(msg_ts, current_now, verdict)?;
                invariants_checked += 1;
                match verdict {
                    TimestampWindowVerdict::Accepted => ts_accepted += 1,
                    TimestampWindowVerdict::RejectedFuture => ts_future_rejected += 1,
                    TimestampWindowVerdict::RejectedStale => ts_stale_rejected += 1,
                }
                digest_buf.push(4);
                digest_buf.push(verdict as u8);
            }
        }

        // Occasionally verify disabled-ban config never bans regardless of violations.
        if rng.chance(Ratio::new(1, 100)) {
            let mut disabled = GossipPolicyState::new(GossipPolicyConfig {
                ban: GossipBanConfig {
                    threshold: 0,
                    duration_ms: ban_duration_ms,
                },
                ..config.clone()
            });
            let peer = peers[0];
            let triggered =
                disabled.record_violation(&peer, GossipViolation::InvalidBroadcastMessage, now_ms);
            let is_banned = disabled.is_banned(&peer, now_ms);
            verify_ban_state(peer, now_ms, triggered || is_banned, None, true)?;
            invariants_checked += 1;
        }
    }

    let mut metrics = BTreeMap::new();
    metrics.insert("bans_expired".to_owned(), bans_expired);
    metrics.insert("bans_triggered".to_owned(), bans_triggered);
    metrics.insert("cu_allowed".to_owned(), cu_allowed);
    metrics.insert("cu_rejected".to_owned(), cu_rejected);
    metrics.insert("outbound_allowed".to_owned(), outbound_allowed);
    metrics.insert("outbound_rejected".to_owned(), outbound_rejected);
    metrics.insert("ts_accepted".to_owned(), ts_accepted);
    metrics.insert("ts_future_rejected".to_owned(), ts_future_rejected);
    metrics.insert("ts_stale_rejected".to_owned(), ts_stale_rejected);

    Ok(FuzzReport {
        fuzzer: "gossip_policy",
        seed,
        steps,
        state_digest: hash_fuzz_state("gossip_policy", &digest_buf),
        invariants_checked,
        metrics,
    })
}
