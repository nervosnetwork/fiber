use super::*;
use crate::gen_rand_fiber_public_key;
use crate::test_utils::generate_store;

impl InternalResult {
    pub fn fail_range_pairs(&mut self, nodes: &[SessionRouteNode], start: usize, end: usize) {
        for index in start.max(1)..=end {
            self.fail_pair(nodes, index);
        }
    }
}

#[test]
fn known_success_bound_is_not_lost_to_large_capacity_float_precision() {
    let (store, _temp_dir) = generate_store();
    let history = PaymentHistory::new(gen_rand_fiber_public_key(), None, store);
    let success_amount = 9_990_000_867_329;
    let fail_amount = success_amount + 1;
    let capacity = 19_980_000_000_000;

    assert_eq!(
        history.get_channel_probability(capacity, success_amount, fail_amount, 10_000),
        1.0
    );
    assert_eq!(
        history.get_channel_probability(capacity, success_amount, fail_amount, fail_amount),
        0.0
    );
}

#[test]
fn zero_fail_amount_relaxes_exponentially_toward_capacity() {
    let (store, _temp_dir) = generate_store();
    let history = PaymentHistory::new(gen_rand_fiber_public_key(), None, store);
    let capacity = 10_000_000_000_000u128; // 100,000 CKB
    let now = mock_timestamp_as_millis_u64();

    // Immediately at failure time, fail_amount=0 blocks all amounts.
    assert_eq!(history.cannot_send(0, now, capacity), 0);

    // After 61 seconds (past DEFAULT_MIN_FAIL_RELAX_INTERVAL), fail_amount=0 must relax
    // meaningfully toward capacity instead of staying pinned at 1 shannon for hours.
    let relaxed_61s = history.cannot_send(0, now.saturating_sub(61_000), capacity);
    assert!(
        relaxed_61s > 10_000,
        "expected fail_amount=0 to relax above 10_000 shannons after 61s, got {relaxed_61s}"
    );
    assert!(
        history.get_channel_probability(capacity, 0, relaxed_61s, 10_000) > 0.0,
        "small payment must be routable again after 61s relaxation"
    );

    // After one full bimodal decay period (30 min), relaxed bound is ~63.2% of capacity.
    let relaxed_30m =
        history.cannot_send(0, now.saturating_sub(DEFAULT_BIMODAL_DECAY_TIME), capacity);
    assert!(
        relaxed_30m > capacity / 2 && relaxed_30m < capacity,
        "expected ~63.2% of capacity after 30m, got {relaxed_30m}"
    );
}
