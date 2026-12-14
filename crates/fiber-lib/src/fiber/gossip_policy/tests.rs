use super::*;

#[test]
fn test_config_rejects_outbound_burst_smaller_than_one_frame() {
    let too_small = super::super::network::MAX_SERVICE_PROTOCOAL_DATA_SIZE - 1;
    for field in ["outbound_peer", "outbound_global"] {
        let json = format!(r#"{{"{field}":{{"burst_bytes":{too_small}}}}}"#);
        let error = serde_json::from_str::<GossipPolicyConfig>(&json).unwrap_err();
        assert!(error.to_string().contains("must hold one gossip frame"));
    }
    let minimum = super::super::network::MAX_SERVICE_PROTOCOAL_DATA_SIZE;
    let json = format!(r#"{{"outbound_peer":{{"burst_bytes":{minimum}}}}}"#);
    assert!(serde_json::from_str::<GossipPolicyConfig>(&json).is_ok());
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
