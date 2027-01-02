use crate::fiber::gossip::MAX_BROADCAST_MESSAGE_TIMESTAMP_DRIFT_MILLIS;
use crate::{next_monotonic_channel_update_timestamp_ms_at, next_monotonic_timestamp_ms_at};

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_next_monotonic_timestamp_ms_at_drift_boundaries() {
    let now = 1_700_000_000_000u64;
    let drift = MAX_BROADCAST_MESSAGE_TIMESTAMP_DRIFT_MILLIS;
    assert_eq!(drift, 60_000);

    // Inclusive boundary: prev = now + 59_999 advances to now + 60_000 (still accepted by gossip).
    assert_eq!(
        next_monotonic_timestamp_ms_at(now, Some(now + drift - 1)),
        now + drift
    );

    // Beyond boundary: prev = now + 60_000 would need now + 60_001, so fall back to now.
    assert_eq!(next_monotonic_timestamp_ms_at(now, Some(now + drift)), now);

    // Far future or u64::MAX falls back to now without overflow.
    assert_eq!(
        next_monotonic_timestamp_ms_at(now, Some(now + drift + 5_000)),
        now
    );
    assert_eq!(next_monotonic_timestamp_ms_at(now, Some(u64::MAX)), now);
}

#[cfg_attr(not(target_arch = "wasm32"), test)]
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
fn test_next_monotonic_channel_update_timestamp_ms_at_parity_and_ceiling() {
    let drift = MAX_BROADCAST_MESSAGE_TIMESTAMP_DRIFT_MILLIS;
    let even_now = 1_700_000_000_000u64;
    let odd_now = even_now + 1;

    // UPDATE_OF_NODE1 (even parity): even prev advances by +2 (never masked back to prev).
    assert_eq!(
        next_monotonic_channel_update_timestamp_ms_at(even_now, Some(even_now + 30_000), true),
        even_now + 30_002
    );
    // UPDATE_OF_NODE1 at prev = even_now + 59_999 (odd): next even is even_now + 60_000 <= max.
    assert_eq!(
        next_monotonic_channel_update_timestamp_ms_at(even_now, Some(even_now + drift - 1), true),
        even_now + drift
    );
    // UPDATE_OF_NODE1 at prev = even_now + 60_000 (even): next even would be +60_002 > max -> fallback.
    assert_eq!(
        next_monotonic_channel_update_timestamp_ms_at(even_now, Some(even_now + drift), true),
        even_now
    );

    // UPDATE_OF_NODE2 (odd parity) with even `now` and prev = even_now + 59_999 (odd):
    // next odd would be even_now + 60_001 > even_now + 60_000 (MessageTooNew), so must fall back
    // to odd `now | 1` rather than overshooting the drift ceiling.
    assert_eq!(
        next_monotonic_channel_update_timestamp_ms_at(even_now, Some(even_now + drift - 1), false),
        even_now | 1
    );

    // UPDATE_OF_NODE2 with odd `now` and prev = odd_now + 59_999 (even):
    // next odd is odd_now + 60_000 == odd_now + drift <= max -> accepted inclusively.
    assert_eq!(
        next_monotonic_channel_update_timestamp_ms_at(odd_now, Some(odd_now + drift - 1), false),
        odd_now + drift
    );
    // UPDATE_OF_NODE2 at prev = odd_now + 60_000 (odd): next odd is +60_002 > max -> fallback.
    assert_eq!(
        next_monotonic_channel_update_timestamp_ms_at(odd_now, Some(odd_now + drift), false),
        odd_now
    );
}
