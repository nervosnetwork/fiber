use crate::fiber::gossip_policy::{
    ByteRateLimitConfig, ByteTokenBucket, ChannelUpdateLimitDecision, ChannelUpdateLimiter,
    ChannelUpdateLimiterKey, ChannelUpdateRateLimitConfig, DiscreteTokenBucket, GossipBanConfig,
    GossipPolicyConfig, GossipPolicyState, GossipViolation,
};
use crate::fiber::{config::FiberConfig, gossip::GossipConfig};
use crate::tests::gen_utils::{gen_rand_channel_outpoint, gen_rand_fiber_public_key};

#[test]
fn test_ban_tracker_marks_peer_banned_after_threshold() {
    let peer = gen_rand_fiber_public_key();
    let now_ms = 1_000;
    let ban_config = GossipBanConfig {
        threshold: 100,
        duration_ms: 600_000,
    };
    let mut tracker = ban_config.build_tracker();

    assert_eq!(tracker.score(&peer, now_ms), 0);
    assert!(!tracker.record_violation(&peer, GossipViolation::PolicyRejectedMessage, now_ms));
    assert_eq!(tracker.score(&peer, now_ms), 25);
    assert!(tracker.record_violation(&peer, GossipViolation::InvalidBroadcastMessage, now_ms));
    assert!(tracker.is_banned(&peer, now_ms));
    assert_eq!(tracker.score(&peer, now_ms), 125);
}

#[test]
fn test_byte_token_bucket_honors_burst_then_refills() {
    let mut bucket = ByteTokenBucket::new(ByteRateLimitConfig {
        rate_bytes_per_sec: 100,
        burst_bytes: 200,
    });

    assert!(bucket.try_consume(150, 0));
    assert!(!bucket.try_consume(60, 0));
    assert!(bucket.try_consume(50, 500));
    assert!(bucket.try_consume(100, 1_500));
    assert!(!bucket.try_consume(101, 1_500));
}

#[test]
fn test_channel_update_limiter_keys_node1_and_node2_separately() {
    let outpoint = gen_rand_channel_outpoint();
    let peer = gen_rand_fiber_public_key();
    let mut limiter = ChannelUpdateRateLimitConfig {
        interval_ms: 60_000,
        burst: 1,
    }
    .build_limiter();

    let node1_key = ChannelUpdateLimiterKey::new(peer, outpoint.clone(), true);
    let node2_key = ChannelUpdateLimiterKey::new(peer, outpoint, false);

    assert!(limiter.try_acquire(&node1_key, 0));
    assert!(!limiter.try_acquire(&node1_key, 0));
    assert!(limiter.try_acquire(&node2_key, 0));
}

#[test]
fn test_channel_update_limiter_rejects_new_keys_when_full() {
    let peer = gen_rand_fiber_public_key();
    let mut limiter = ChannelUpdateRateLimitConfig {
        interval_ms: 60_000,
        burst: 1,
    }
    .build_limiter_with_max_entries(2);

    let key1 = ChannelUpdateLimiterKey::new(peer, gen_rand_channel_outpoint(), true);
    let key2 = ChannelUpdateLimiterKey::new(peer, gen_rand_channel_outpoint(), true);
    let key3 = ChannelUpdateLimiterKey::new(peer, gen_rand_channel_outpoint(), true);

    assert!(limiter.try_acquire(&key1, 1));
    assert!(limiter.try_acquire(&key2, 2));
    assert_eq!(limiter.tracked_keys(), 2);

    assert!(!limiter.try_acquire(&key3, 3));
    assert_eq!(limiter.tracked_keys(), 2);

    assert!(!limiter.try_acquire(&key1, 4));
    assert!(limiter.try_acquire(&key1, 60_001));
    assert_eq!(limiter.tracked_keys(), 2);
}

#[test]
fn test_channel_update_limiter_prunes_idle_keys_before_accepting_new_key() {
    let peer = gen_rand_fiber_public_key();
    let mut limiter = ChannelUpdateRateLimitConfig {
        interval_ms: 60_000,
        burst: 1,
    }
    .build_limiter_with_max_entries(2);

    let key1 = ChannelUpdateLimiterKey::new(peer, gen_rand_channel_outpoint(), true);
    let key2 = ChannelUpdateLimiterKey::new(peer, gen_rand_channel_outpoint(), true);
    let key3 = ChannelUpdateLimiterKey::new(peer, gen_rand_channel_outpoint(), true);

    assert!(limiter.try_acquire(&key1, 0));
    assert!(limiter.try_acquire(&key2, 1));
    assert_eq!(limiter.tracked_keys(), 2);

    assert!(limiter.try_acquire(&key3, 60_001));
    assert_eq!(limiter.tracked_keys(), 1);
    assert!(!limiter.try_acquire(&key3, 60_001));
}

#[test]
fn test_gossip_policy_config_default_contains_recommended_values() {
    let config = GossipPolicyConfig::default();

    assert_eq!(config.ban.threshold, 100);
    assert_eq!(config.ban.duration_ms, 600_000);
    assert_eq!(config.outbound_global.rate_bytes_per_sec, 1_024_000);
    assert_eq!(config.outbound_global.burst_bytes, 2_048_000);
    assert_eq!(config.outbound_peer.rate_bytes_per_sec, 51_200);
    assert_eq!(config.outbound_peer.burst_bytes, 102_400);
    assert_eq!(config.outbound_delay_queue_capacity, 1_024);
    assert_eq!(config.inbound_channel_update.interval_ms, 60_000);
    assert_eq!(config.inbound_channel_update.burst, 10);
}

#[test]
fn test_gossip_config_uses_default_policy_config() {
    let config = FiberConfig::default();
    let gossip_config = GossipConfig::from(&config);

    assert_eq!(gossip_config.policy, GossipPolicyConfig::default());
}

#[test]
fn test_zero_values_disable_corresponding_limiters() {
    let config = FiberConfig {
        gossip_policy: GossipPolicyConfig {
            ban: GossipBanConfig {
                threshold: 0,
                duration_ms: 0,
            },
            outbound_global: ByteRateLimitConfig {
                rate_bytes_per_sec: 0,
                burst_bytes: 0,
            },
            outbound_peer: ByteRateLimitConfig {
                rate_bytes_per_sec: 0,
                burst_bytes: 0,
            },
            outbound_delay_queue_capacity: 0,
            inbound_channel_update: ChannelUpdateRateLimitConfig {
                interval_ms: 0,
                burst: 0,
            },
        },
        ..FiberConfig::default()
    };

    let gossip_config = GossipConfig::from(&config);

    assert!(gossip_config.policy.ban.is_disabled());
    assert!(gossip_config.policy.outbound_global.is_disabled());
    assert!(gossip_config.policy.outbound_peer.is_disabled());
    assert!(gossip_config.policy.inbound_channel_update.is_disabled());
}

#[test]
fn test_gossip_policy_config_deserializes_partial_defaults() {
    let config: GossipPolicyConfig =
        serde_json::from_str(r#"{"ban":{"threshold":0},"outbound_peer":{"burst_bytes":2048}}"#)
            .expect("deserialize gossip policy config");

    assert_eq!(config.ban.threshold, 0);
    assert_eq!(config.ban.duration_ms, 600_000);
    assert_eq!(config.outbound_global.rate_bytes_per_sec, 1_024_000);
    assert_eq!(config.outbound_global.burst_bytes, 2_048_000);
    assert_eq!(config.outbound_peer.rate_bytes_per_sec, 51_200);
    assert_eq!(config.outbound_peer.burst_bytes, 2_048);
    assert_eq!(config.outbound_delay_queue_capacity, 1_024);
    assert_eq!(config.inbound_channel_update.interval_ms, 60_000);
    assert_eq!(config.inbound_channel_update.burst, 10);
}

#[test]
fn test_outbound_single_message_capacity_ignores_disabled_limiters() {
    let global_disabled = GossipPolicyState::new(GossipPolicyConfig {
        ban: GossipBanConfig::default(),
        outbound_global: ByteRateLimitConfig {
            rate_bytes_per_sec: 0,
            burst_bytes: 0,
        },
        outbound_peer: ByteRateLimitConfig {
            rate_bytes_per_sec: 100,
            burst_bytes: 100,
        },
        outbound_delay_queue_capacity: 16,
        inbound_channel_update: ChannelUpdateRateLimitConfig {
            interval_ms: 60_000,
            burst: 10,
        },
    });
    assert!(!global_disabled.outbound_message_exceeds_single_message_capacity(100));
    assert!(global_disabled.outbound_message_exceeds_single_message_capacity(101));

    let peer_disabled = GossipPolicyState::new(GossipPolicyConfig {
        ban: GossipBanConfig::default(),
        outbound_global: ByteRateLimitConfig {
            rate_bytes_per_sec: 200,
            burst_bytes: 200,
        },
        outbound_peer: ByteRateLimitConfig {
            rate_bytes_per_sec: 0,
            burst_bytes: 0,
        },
        outbound_delay_queue_capacity: 16,
        inbound_channel_update: ChannelUpdateRateLimitConfig {
            interval_ms: 60_000,
            burst: 10,
        },
    });
    assert!(!peer_disabled.outbound_message_exceeds_single_message_capacity(200));
    assert!(peer_disabled.outbound_message_exceeds_single_message_capacity(201));
}

#[test]
fn test_ban_tracker_expires_and_resets_state() {
    let peer = gen_rand_fiber_public_key();
    let mut tracker = GossipBanConfig {
        threshold: 100,
        duration_ms: 100,
    }
    .build_tracker();

    assert!(tracker.record_violation(&peer, GossipViolation::InvalidBroadcastMessage, 1_000));
    assert!(tracker.is_banned(&peer, 1_050));
    assert_eq!(tracker.score(&peer, 1_050), 100);
    assert!(!tracker.is_banned(&peer, 1_100));
    assert_eq!(tracker.score(&peer, 1_100), 0);
}

#[test]
fn test_ban_tracker_prunes_expired_entries_without_reaccess() {
    let peer1 = gen_rand_fiber_public_key();
    let peer2 = gen_rand_fiber_public_key();
    let peer3 = gen_rand_fiber_public_key();
    let mut tracker = GossipBanConfig {
        threshold: 100,
        duration_ms: 100,
    }
    .build_tracker_with_max_entries(10);

    assert!(tracker.record_violation(&peer1, GossipViolation::InvalidBroadcastMessage, 1_000));
    assert!(tracker.record_violation(&peer2, GossipViolation::InvalidBroadcastMessage, 1_010));
    assert!(!tracker.record_violation(&peer3, GossipViolation::PolicyRejectedMessage, 1_020));
    assert_eq!(tracker.tracked_peers(), 3);

    tracker.prune_expired(1_200);

    assert_eq!(tracker.tracked_peers(), 0);
}

#[test]
fn test_ban_tracker_cap_evicts_oldest_low_priority_entry_first() {
    let peer1 = gen_rand_fiber_public_key();
    let peer2 = gen_rand_fiber_public_key();
    let peer3 = gen_rand_fiber_public_key();
    let mut tracker = GossipBanConfig {
        threshold: 100,
        duration_ms: 1_000,
    }
    .build_tracker_with_max_entries(2);

    assert!(!tracker.record_violation(&peer1, GossipViolation::PolicyRejectedMessage, 1_000));
    assert!(tracker.record_violation(&peer2, GossipViolation::InvalidBroadcastMessage, 1_010));
    assert_eq!(tracker.tracked_peers(), 2);

    assert!(tracker.record_violation(&peer3, GossipViolation::InvalidBroadcastMessage, 1_020));

    assert_eq!(tracker.tracked_peers(), 2);
    assert_eq!(tracker.score(&peer1, 1_020), 0);
    assert!(tracker.is_banned(&peer2, 1_020));
    assert!(tracker.is_banned(&peer3, 1_020));
}

#[test]
fn test_channel_update_limiter_refills_one_token_per_interval() {
    let key = ChannelUpdateLimiterKey::new(
        gen_rand_fiber_public_key(),
        gen_rand_channel_outpoint(),
        true,
    );
    let mut limiter = ChannelUpdateRateLimitConfig {
        interval_ms: 60_000,
        burst: 1,
    }
    .build_limiter();

    assert!(limiter.try_acquire(&key, 0));
    assert!(!limiter.try_acquire(&key, 1));
    assert!(limiter.try_acquire(&key, 60_000));
}

#[test]
fn test_gossip_policy_state_applies_global_and_peer_outbound_limits() {
    let mut state = GossipPolicyState::new(GossipPolicyConfig {
        ban: GossipBanConfig::default(),
        outbound_global: ByteRateLimitConfig {
            rate_bytes_per_sec: 100,
            burst_bytes: 100,
        },
        outbound_peer: ByteRateLimitConfig {
            rate_bytes_per_sec: 50,
            burst_bytes: 50,
        },
        outbound_delay_queue_capacity: 16,
        inbound_channel_update: ChannelUpdateRateLimitConfig {
            interval_ms: 60_000,
            burst: 10,
        },
    });
    let peer = gen_rand_fiber_public_key();

    assert!(state.allow_outbound_message(&peer, 40, 0));
    assert!(!state.allow_outbound_message(&peer, 20, 0));
    assert!(state.allow_outbound_message(&peer, 20, 1_000));
}

#[test]
fn test_gossip_policy_state_reserves_outbound_delay_from_current_tokens() {
    let mut state = GossipPolicyState::new(GossipPolicyConfig {
        ban: GossipBanConfig::default(),
        outbound_global: ByteRateLimitConfig {
            rate_bytes_per_sec: 1_000,
            burst_bytes: 1_000,
        },
        outbound_peer: ByteRateLimitConfig {
            rate_bytes_per_sec: 50,
            burst_bytes: 50,
        },
        outbound_delay_queue_capacity: 16,
        inbound_channel_update: ChannelUpdateRateLimitConfig {
            interval_ms: 60_000,
            burst: 10,
        },
    });
    let peer = gen_rand_fiber_public_key();

    assert_eq!(state.reserve_outbound_message(&peer, 40, 0), 0);
    assert_eq!(state.reserve_outbound_message(&peer, 20, 0), 200);
    assert_eq!(state.reserve_outbound_message(&peer, 20, 0), 600);
}

#[test]
fn test_channel_update_limiter_isolated_per_peer_for_same_channel_side() {
    let outpoint = gen_rand_channel_outpoint();
    let peer1 = gen_rand_fiber_public_key();
    let peer2 = gen_rand_fiber_public_key();
    let mut limiter = ChannelUpdateRateLimitConfig {
        interval_ms: 60_000,
        burst: 1,
    }
    .build_limiter();

    let key_peer1 = ChannelUpdateLimiterKey::new(peer1, outpoint.clone(), true);
    let key_peer2 = ChannelUpdateLimiterKey::new(peer2, outpoint, true);

    assert!(limiter.try_acquire(&key_peer1, 0));
    assert!(!limiter.try_acquire(&key_peer1, 0));
    assert!(limiter.try_acquire(&key_peer2, 0));
}

#[test]
fn test_outbound_single_message_capacity_detection() {
    let state = GossipPolicyState::new(GossipPolicyConfig {
        ban: GossipBanConfig::default(),
        outbound_global: ByteRateLimitConfig {
            rate_bytes_per_sec: 1_024,
            burst_bytes: 2_048,
        },
        outbound_peer: ByteRateLimitConfig {
            rate_bytes_per_sec: 100,
            burst_bytes: 100,
        },
        outbound_delay_queue_capacity: 16,
        inbound_channel_update: ChannelUpdateRateLimitConfig {
            interval_ms: 60_000,
            burst: 10,
        },
    });

    assert!(state.outbound_message_exceeds_single_message_capacity(101));
    assert!(!state.outbound_message_exceeds_single_message_capacity(100));
}

#[test]
fn test_channel_update_limiter_distinguishes_peer_and_global_capacity_limits() {
    let peer1 = gen_rand_fiber_public_key();
    let peer2 = gen_rand_fiber_public_key();
    let mut limiter = ChannelUpdateLimiter::with_limits(
        ChannelUpdateRateLimitConfig {
            interval_ms: 60_000,
            burst: 1,
        },
        3,
        2,
    );

    let peer1_key1 = ChannelUpdateLimiterKey::new(peer1, gen_rand_channel_outpoint(), true);
    let peer1_key2 = ChannelUpdateLimiterKey::new(peer1, gen_rand_channel_outpoint(), true);
    let peer1_key3 = ChannelUpdateLimiterKey::new(peer1, gen_rand_channel_outpoint(), true);
    let peer2_key1 = ChannelUpdateLimiterKey::new(peer2, gen_rand_channel_outpoint(), true);
    let peer2_key2 = ChannelUpdateLimiterKey::new(peer2, gen_rand_channel_outpoint(), true);

    assert_eq!(
        limiter.try_acquire_decision(&peer1_key1, 1),
        ChannelUpdateLimitDecision::Allowed
    );
    assert_eq!(
        limiter.try_acquire_decision(&peer1_key2, 2),
        ChannelUpdateLimitDecision::Allowed
    );
    // Peer 1 reached its per-peer limit (2) while global capacity (3) still has room.
    assert_eq!(
        limiter.try_acquire_decision(&peer1_key3, 3),
        ChannelUpdateLimitDecision::PeerRateLimited
    );
    assert_eq!(limiter.tracked_keys(), 2);

    // Peer 2 fills the remaining global slot (3/3).
    assert_eq!(
        limiter.try_acquire_decision(&peer2_key1, 4),
        ChannelUpdateLimitDecision::Allowed
    );
    assert_eq!(limiter.tracked_keys(), 3);

    // Peer 2 is still below its per-peer limit (1 < 2), so the rejection must be global capacity.
    assert_eq!(
        limiter.try_acquire_decision(&peer2_key2, 5),
        ChannelUpdateLimitDecision::GlobalCapacityExceeded
    );
    assert_eq!(limiter.tracked_keys(), 3);
}

#[test]
fn test_channel_update_limiter_evicts_non_exhausted_peer_entries_for_many_distinct_channels() {
    let peer = gen_rand_fiber_public_key();
    let mut limiter = ChannelUpdateLimiter::new(ChannelUpdateRateLimitConfig::default());

    // 1,001 distinct channels = 2,002 directional ChannelUpdates (> 2,000 per-peer cap)
    // within the same 60s window must all be allowed without false rate-limiting.
    for i in 0..1_001u64 {
        let outpoint = gen_rand_channel_outpoint();
        let node1_key = ChannelUpdateLimiterKey::new(peer, outpoint.clone(), true);
        let node2_key = ChannelUpdateLimiterKey::new(peer, outpoint, false);
        assert_eq!(
            limiter.try_acquire_decision(&node1_key, 1_000 + i),
            ChannelUpdateLimitDecision::Allowed
        );
        assert_eq!(
            limiter.try_acquire_decision(&node2_key, 1_000 + i),
            ChannelUpdateLimitDecision::Allowed
        );
    }

    assert_eq!(limiter.tracked_keys(), 2_000);
}

#[test]
fn test_channel_update_limiter_preserves_exhausted_bucket_during_peer_eviction() {
    let peer = gen_rand_fiber_public_key();
    let mut limiter = ChannelUpdateLimiter::with_limits(
        ChannelUpdateRateLimitConfig {
            interval_ms: 60_000,
            burst: 2,
        },
        10,
        3,
    );

    let spammed = ChannelUpdateLimiterKey::new(peer, gen_rand_channel_outpoint(), true);
    assert_eq!(
        limiter.try_acquire_decision(&spammed, 1),
        ChannelUpdateLimitDecision::Allowed
    );
    assert_eq!(
        limiter.try_acquire_decision(&spammed, 2),
        ChannelUpdateLimitDecision::Allowed
    );
    assert_eq!(
        limiter.try_acquire_decision(&spammed, 3),
        ChannelUpdateLimitDecision::PeerRateLimited
    );

    // Relaying many distinct single-hit channels must evict earlier non-exhausted decoys,
    // never the exhausted spammed bucket.
    for i in 0..5u64 {
        let decoy = ChannelUpdateLimiterKey::new(peer, gen_rand_channel_outpoint(), true);
        assert_eq!(
            limiter.try_acquire_decision(&decoy, 10 + i),
            ChannelUpdateLimitDecision::Allowed
        );
    }
    assert_eq!(limiter.tracked_keys(), 3);
    assert_eq!(
        limiter.try_acquire_decision(&spammed, 20),
        ChannelUpdateLimitDecision::PeerRateLimited
    );

    // Exhausting all remaining per-peer slots prevents further eviction and rate-limits new keys.
    let exhausted2 = ChannelUpdateLimiterKey::new(peer, gen_rand_channel_outpoint(), true);
    let exhausted3 = ChannelUpdateLimiterKey::new(peer, gen_rand_channel_outpoint(), true);
    for (ts, key) in [
        (30, &exhausted2),
        (31, &exhausted2),
        (32, &exhausted3),
        (33, &exhausted3),
    ] {
        assert_eq!(
            limiter.try_acquire_decision(key, ts),
            ChannelUpdateLimitDecision::Allowed
        );
    }
    let overflow = ChannelUpdateLimiterKey::new(peer, gen_rand_channel_outpoint(), true);
    assert_eq!(
        limiter.try_acquire_decision(&overflow, 34),
        ChannelUpdateLimitDecision::PeerRateLimited
    );
}

#[test]
fn test_channel_update_limiter_peer_eviction_does_not_evict_other_peer() {
    let peer1 = gen_rand_fiber_public_key();
    let peer2 = gen_rand_fiber_public_key();
    let mut limiter = ChannelUpdateLimiter::with_limits(
        ChannelUpdateRateLimitConfig {
            interval_ms: 60_000,
            burst: 2,
        },
        4,
        2,
    );

    let peer2_key = ChannelUpdateLimiterKey::new(peer2, gen_rand_channel_outpoint(), true);
    assert_eq!(
        limiter.try_acquire_decision(&peer2_key, 1),
        ChannelUpdateLimitDecision::Allowed
    );

    let peer1_key1 = ChannelUpdateLimiterKey::new(peer1, gen_rand_channel_outpoint(), true);
    let peer1_key2 = ChannelUpdateLimiterKey::new(peer1, gen_rand_channel_outpoint(), true);
    for (ts, key) in [
        (2, &peer1_key1),
        (3, &peer1_key1),
        (4, &peer1_key2),
        (5, &peer1_key2),
    ] {
        assert_eq!(
            limiter.try_acquire_decision(key, ts),
            ChannelUpdateLimitDecision::Allowed
        );
    }

    // Peer 1's own slots are all exhausted; it must NOT evict peer 2's non-exhausted key.
    let peer1_key3 = ChannelUpdateLimiterKey::new(peer1, gen_rand_channel_outpoint(), true);
    assert_eq!(
        limiter.try_acquire_decision(&peer1_key3, 6),
        ChannelUpdateLimitDecision::PeerRateLimited
    );
    assert_eq!(
        limiter.try_acquire_decision(&peer2_key, 7),
        ChannelUpdateLimitDecision::Allowed
    );
    assert_eq!(
        limiter.try_acquire_decision(&peer2_key, 8),
        ChannelUpdateLimitDecision::PeerRateLimited
    );
}

#[test]
fn test_channel_update_limiter_evicts_higher_available_before_older_hot_key() {
    let peer = gen_rand_fiber_public_key();
    let mut limiter = ChannelUpdateLimiter::with_limits(
        ChannelUpdateRateLimitConfig {
            interval_ms: 60_000,
            burst: 3,
        },
        10,
        2,
    );

    let hot_key = ChannelUpdateLimiterKey::new(peer, gen_rand_channel_outpoint(), true);
    let cold_key = ChannelUpdateLimiterKey::new(peer, gen_rand_channel_outpoint(), true);
    let third_key = ChannelUpdateLimiterKey::new(peer, gen_rand_channel_outpoint(), true);

    // hot_key: available=1, last_used_ms=2 (older, hotter)
    assert_eq!(
        limiter.try_acquire_decision(&hot_key, 1),
        ChannelUpdateLimitDecision::Allowed
    );
    assert_eq!(
        limiter.try_acquire_decision(&hot_key, 2),
        ChannelUpdateLimitDecision::Allowed
    );
    // cold_key: available=2, last_used_ms=3 (newer, colder)
    assert_eq!(
        limiter.try_acquire_decision(&cold_key, 3),
        ChannelUpdateLimitDecision::Allowed
    );

    // Inserting third_key must evict cold_key (higher available), preserving hot_key.
    assert_eq!(
        limiter.try_acquire_decision(&third_key, 4),
        ChannelUpdateLimitDecision::Allowed
    );
    assert_eq!(
        limiter.try_acquire_decision(&hot_key, 5),
        ChannelUpdateLimitDecision::Allowed
    );
    assert_eq!(
        limiter.try_acquire_decision(&hot_key, 6),
        ChannelUpdateLimitDecision::PeerRateLimited
    );
}

#[test]
fn test_channel_update_limiter_global_eviction_prevents_new_peer_starvation() {
    let peer1 = gen_rand_fiber_public_key();
    let peer2 = gen_rand_fiber_public_key();
    let peer3 = gen_rand_fiber_public_key();
    let mut limiter = ChannelUpdateLimiter::with_limits(
        ChannelUpdateRateLimitConfig {
            interval_ms: 60_000,
            burst: 2,
        },
        4,
        2,
    );

    // peer1 and peer2 saturate the global table (4/4) with single-hit (non-exhausted) entries.
    for (ts, peer) in [(1, peer1), (2, peer1), (3, peer2), (4, peer2)] {
        let key = ChannelUpdateLimiterKey::new(peer, gen_rand_channel_outpoint(), true);
        assert_eq!(
            limiter.try_acquire_decision(&key, ts),
            ChannelUpdateLimitDecision::Allowed
        );
    }
    assert_eq!(limiter.tracked_keys(), 4);

    // A new peer (peer3) must not be starved with GlobalCapacityExceeded.
    let peer3_key = ChannelUpdateLimiterKey::new(peer3, gen_rand_channel_outpoint(), true);
    assert_eq!(
        limiter.try_acquire_decision(&peer3_key, 5),
        ChannelUpdateLimitDecision::Allowed
    );
    assert_eq!(limiter.tracked_keys(), 4);
}

#[test]
fn test_discrete_token_bucket_unix_timestamp_no_u32_truncation_or_clock_step_back_refill() {
    let mut bucket = DiscreteTokenBucket::new(5, 400);
    let t0 = 1_770_000_000_000_u64;

    for _ in 0..400 {
        assert!(bucket.try_consume(t0));
    }
    assert!(!bucket.try_consume(t0));
    // A 1ms backward clock step must not wrap `(elapsed / 5) as u32` to `u32::MAX` and refill.
    assert!(!bucket.try_consume(t0 - 1));
    // An idle gap of exactly `2^32` intervals must not wrap `refill` to `0`.
    assert!(bucket.try_consume(t0 + (1u64 << 32) * 5));
}

#[test]
fn test_channel_update_limiter_anchors_first_refill_to_first_timestamp() {
    let key = ChannelUpdateLimiterKey::new(
        gen_rand_fiber_public_key(),
        gen_rand_channel_outpoint(),
        true,
    );
    let mut limiter = ChannelUpdateRateLimitConfig {
        interval_ms: 60_000,
        burst: 1,
    }
    .build_limiter();
    let t0 = 1_770_000_059_999_u64;

    assert!(limiter.try_acquire(&key, t0));
    assert!(!limiter.try_acquire(&key, t0 + 1));
    assert!(limiter.try_acquire(&key, t0 + 60_000));
}
