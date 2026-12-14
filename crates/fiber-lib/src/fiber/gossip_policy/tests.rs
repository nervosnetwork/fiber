use super::*;

#[test]
fn test_config_accepts_legacy_outbound_burst_with_safe_effective_capacity() {
    let minimum = super::super::network::MAX_SERVICE_PROTOCOAL_DATA_SIZE as u64;
    for field in ["outbound_peer", "outbound_global"] {
        let json = format!(r#"{{"{field}":{{"burst_bytes":102400}}}}"#);
        let config = serde_json::from_str::<GossipPolicyConfig>(&json)
            .expect("old explicit burst must not prevent startup");
        let effective_burst = if field == "outbound_peer" {
            config.outbound_peer.burst_bytes
        } else {
            config.outbound_global.burst_bytes
        };
        assert_eq!(effective_burst, minimum);
    }
    let config = serde_json::from_str::<GossipPolicyConfig>(
        r#"{"outbound_peer":{"burst_bytes":0,"rate_bytes_per_sec":0}}"#,
    )
    .expect("disabled limit is unchanged");
    assert_eq!(config.outbound_peer.burst_bytes, 0);
}

#[test]
fn test_config_raises_outbound_rate_for_get_response_deadline() {
    let config = serde_json::from_str::<GossipPolicyConfig>(
        r#"{"outbound_peer":{"rate_bytes_per_sec":2000},"outbound_global":{"rate_bytes_per_sec":2000}}"#,
    )
    .expect("low rate remains a valid operator config");
    let min_rate = (super::super::network::MAX_SERVICE_PROTOCOAL_DATA_SIZE as u64).div_ceil(10);
    assert!(config.outbound_peer.rate_bytes_per_sec >= min_rate);
    assert!(config.outbound_global.rate_bytes_per_sec >= min_rate);

    let mut policy = GossipPolicyState::new(config);
    let peer = crate::tests::gen_utils::gen_rand_fiber_public_key();
    assert_eq!(policy.reserve_outbound_message(&peer, 120_000, 0), 0);
    assert!(policy.reserve_outbound_message(&peer, 120_000, 0) < 10_000);
}

impl ChannelUpdateLimiter {
    pub(crate) fn tracked_keys(&self) -> usize {
        self.buckets.len()
    }
}

impl ChannelUpdateRateLimitConfig {
    pub(crate) fn build_limiter_with_max_entries(
        &self,
        max_entries: usize,
    ) -> ChannelUpdateLimiter {
        ChannelUpdateLimiter::with_max_entries(self.clone(), max_entries)
    }
}
