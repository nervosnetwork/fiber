//! Stateful micro-fuzzer for real production `fnn::fiber::gossip_policy`:
//! `GossipPolicyState`, `GossipBanTracker`, `ByteTokenBucket`, and `ChannelUpdateLimiter`.
//!
//! Exercises `ExpiryClock` `{-1, 0, +1}` ms boundary jumps across ban expirations (checking BOTH
//! `now < ban_until` active-ban enforcement and `now >= ban_until` expiration) and verifies Sybil
//! isolation (honest peers are never banned or starved by a Sybil peer exhausting the same channel
//! limiter).

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{ensure, Result};
use ckb_types::packed::OutPoint;
use ckb_types::prelude::*;
use fiber_types::Pubkey;
use fnn::fiber::gossip_policy::{
    ByteRateLimitConfig, ChannelUpdateLimiter, ChannelUpdateLimiterKey,
    ChannelUpdateRateLimitConfig, GossipBanConfig, GossipPolicyConfig, GossipPolicyState,
    GossipViolation,
};
use secp256k1::{PublicKey, Secp256k1, SecretKey};

use crate::prng::{ExpiryClock, HotColdPool, Ratio, SimPrng};

fn pubkey_from_index(idx: u8) -> Pubkey {
    let secp = Secp256k1::new();
    let mut raw = [0u8; 32];
    raw[31] = idx.saturating_add(1);
    raw[0] = 0x5A;
    let sk = SecretKey::from_slice(&raw).expect("valid sk");
    PublicKey::from_secret_key(&secp, &sk).into()
}

fn outpoint_from_index(idx: u32) -> OutPoint {
    let mut tx_hash = [0u8; 32];
    tx_hash[0..4].copy_from_slice(&idx.to_le_bytes());
    tx_hash[31] = 0xEE;
    OutPoint::new(tx_hash.pack(), idx % 4)
}

const ALL_VIOLATIONS: [GossipViolation; 3] = [
    GossipViolation::InvalidSyncResponse,
    GossipViolation::InvalidBroadcastMessage,
    GossipViolation::PolicyRejectedMessage,
];

/// Run `steps` stateful transitions against real `GossipPolicyState` and
/// `ChannelUpdateLimiter`, returning a deterministic state digest.
pub fn run_gossip_policy_fuzz(seed: u64, steps: usize) -> Result<String> {
    let mut rng = SimPrng::from_seed(seed).fork("gossip_policy_fuzz");
    let ban_duration_ms = rng.range_u64(5_000, 60_000);
    let ban_threshold = rng.range_u64(25, 125) as u32;
    let global_burst = rng.range_u64(4_096, 65_536);
    let peer_burst = rng.range_u64(1_024, global_burst);
    let global_rate = rng.range_u64(512, 32_768);
    let peer_rate = rng.range_u64(256, global_rate);
    let cu_interval_ms = rng.range_u64(1_000, 10_000);
    let cu_burst = rng.range_usize(1, 5) as u32;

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

    let honest_peers: Vec<Pubkey> = (0..4u8).map(pubkey_from_index).collect();
    let sybil_peers: Vec<Pubkey> = (4..20u8).map(pubkey_from_index).collect();
    let sybil_pool = HotColdPool::new(sybil_peers, 4);
    let honest_set: BTreeSet<Pubkey> = honest_peers.iter().copied().collect();
    let channels: Vec<OutPoint> = (0..8u32).map(outpoint_from_index).collect();

    let mut clock = ExpiryClock::new(1_700_000_000_000);
    let mut expected_ban_until: BTreeMap<Pubkey, u64> = BTreeMap::new();
    let mut banned_events: u64 = 0;
    let mut ban_active_checks: u64 = 0;
    let mut ban_expired_checks: u64 = 0;
    let mut allowed_outbound: u64 = 0;
    let mut denied_outbound: u64 = 0;
    let mut cu_allowed: u64 = 0;
    let mut cu_denied: u64 = 0;

    // Guarantee mandatory ops (violations, honest peer checks, clock advance) remain active.
    let mut op_weights = rng.enum_weights::<5>(4);
    for mandatory in [0usize, 1, 4] {
        if op_weights[mandatory] == 0 {
            op_weights[mandatory] = rng.range_u64(1, 8);
        }
    }

    for step in 0..steps {
        let now_ms = clock.now_ms();
        match rng.choose_weighted(&op_weights) {
            0 => {
                // Sybil violation burst + ban boundary tracking.
                let peer = *sybil_pool.pick(&mut rng);
                let v = ALL_VIOLATIONS[rng.index(ALL_VIOLATIONS.len())];
                let newly_banned = policy.record_violation(&peer, v, now_ms);
                if newly_banned {
                    banned_events += 1;
                    let until = now_ms.saturating_add(ban_duration_ms);
                    expected_ban_until.insert(peer, until);
                    clock.track_deadline(until);
                    ensure!(
                        policy.is_banned(&peer, now_ms),
                        "gossip_policy_fuzz step={step}: peer {peer:?} newly banned at {now_ms} must report is_banned=true"
                    );
                }
            }
            1 => {
                // Verify honest peer is NEVER banned even under maximum Sybil pressure.
                let honest = honest_peers[rng.index(honest_peers.len())];
                ensure!(
                    !policy.is_banned(&honest, now_ms),
                    "gossip_policy_fuzz step={step}: honest peer {honest:?} was falsely banned at {now_ms}"
                );
                let msg_bytes = rng.range_u64(64, peer_burst);
                if policy.allow_outbound_message(&honest, msg_bytes, now_ms) {
                    allowed_outbound += 1;
                } else {
                    denied_outbound += 1;
                }
            }
            2 => {
                // Sybil outbound flood: oversized messages (> peer_burst) MUST be denied.
                let peer = *sybil_pool.pick(&mut rng);
                let oversized = rng.chance(Ratio::new(1, 3));
                let bytes = if oversized {
                    peer_burst.saturating_add(rng.range_u64(1, 4096))
                } else {
                    rng.range_u64(1, peer_burst)
                };
                let ok = policy.allow_outbound_message(&peer, bytes, now_ms);
                if oversized {
                    ensure!(
                        !ok,
                        "gossip_policy_fuzz step={step}: oversized outbound {bytes} > peer_burst {peer_burst} was unexpectedly allowed"
                    );
                }
                if ok {
                    allowed_outbound += 1;
                } else {
                    denied_outbound += 1;
                }
            }
            3 => {
                // ChannelUpdateLimiter Sybil isolation check: exhausting a sybil key in one window
                // must deny the very next acquire on that key while a fresh honest peer on the
                // SAME (channel, is_node1) stays isolated.
                let ch = channels[rng.index(channels.len())].clone();
                let is_node1 = rng.bool();
                let sybil = *sybil_pool.pick(&mut rng);
                let sybil_key = ChannelUpdateLimiterKey::new(sybil, ch.clone(), is_node1);
                for _ in 0..=(cu_burst as usize) {
                    if cu_limiter.try_acquire(&sybil_key, now_ms) {
                        cu_allowed += 1;
                    } else {
                        cu_denied += 1;
                    }
                }
                clock.track_deadline(now_ms.saturating_add(cu_interval_ms));
                ensure!(
                    !cu_limiter.try_acquire(&sybil_key, now_ms),
                    "gossip_policy_fuzz step={step}: ChannelUpdateLimiter allowed > burst={cu_burst}"
                );
                // Fresh isolated honest key (unique per-channel check after refill window).
                let fresh_honest = pubkey_from_index(200);
                let fresh_key = ChannelUpdateLimiterKey::new(fresh_honest, ch, is_node1);
                let mut isolated_limiter =
                    ChannelUpdateLimiter::new(config.inbound_channel_update.clone());
                for _ in 0..=(cu_burst as usize) {
                    let _ = isolated_limiter.try_acquire(&sybil_key, now_ms);
                }
                ensure!(
                    isolated_limiter.try_acquire(&fresh_key, now_ms),
                    "gossip_policy_fuzz step={step}: Sybil ChannelUpdate exhaustion leaked to honest peer on same channel!"
                );
            }
            _ => {
                // Advance ExpiryClock across {-1, 0, +1} boundaries and verify BOTH active bans
                // (`new_now < until`, including `until - 1`) AND expired bans (`new_now >= until`).
                let new_now = clock.advance(&mut rng, 15_000);
                for &h in &honest_set {
                    ensure!(
                        !policy.is_banned(&h, new_now),
                        "gossip_policy_fuzz step={step}: honest peer {h:?} became banned after time jump to {new_now}"
                    );
                }
                let mut expired = Vec::new();
                for (&p, &until) in &expected_ban_until {
                    if new_now < until {
                        ensure!(
                            policy.is_banned(&p, new_now),
                            "gossip_policy_fuzz step={step}: peer {p:?} ban expired early at {new_now} < until={until}"
                        );
                        ban_active_checks += 1;
                    } else {
                        expired.push(p);
                    }
                }
                for p in expired {
                    expected_ban_until.remove(&p);
                    ensure!(
                        !policy.is_banned(&p, new_now),
                        "gossip_policy_fuzz step={step}: peer {p:?} remained banned past ban_until at {new_now}"
                    );
                    ban_expired_checks += 1;
                }
            }
        }
    }

    // Liveness check after full refill window: honest peer must succeed on outbound + channel update.
    let heal_now = clock
        .now_ms()
        .saturating_add(ban_duration_ms)
        .saturating_add(cu_interval_ms.saturating_mul(u64::from(cu_burst) + 1))
        .saturating_add(60_000);
    let honest = honest_peers[0];
    ensure!(
        policy.allow_outbound_message(&honest, peer_burst.min(1024), heal_now),
        "gossip_policy_fuzz: honest peer starved after refill window at {heal_now}"
    );
    let honest_cu_key = ChannelUpdateLimiterKey::new(honest, channels[0].clone(), true);
    ensure!(
        cu_limiter.try_acquire(&honest_cu_key, heal_now),
        "gossip_policy_fuzz: honest peer channel update starved after window expiry at {heal_now}"
    );

    if steps >= 200 {
        ensure!(
            banned_events > 0 && ban_active_checks > 0 && ban_expired_checks > 0,
            "gossip_policy_fuzz anti-vacuity failed: banned={banned_events} active_checks={ban_active_checks} expired_checks={ban_expired_checks}"
        );
    }

    let mut hasher = ckb_hash::new_blake2b();
    hasher.update(b"gossip_policy_fuzz");
    for v in [
        banned_events,
        ban_active_checks,
        ban_expired_checks,
        allowed_outbound,
        denied_outbound,
        cu_allowed,
        cu_denied,
        clock.now_ms(),
    ] {
        hasher.update(&v.to_le_bytes());
    }
    let mut out = [0u8; 32];
    hasher.finalize(&mut out);
    Ok(hex::encode(out))
}
