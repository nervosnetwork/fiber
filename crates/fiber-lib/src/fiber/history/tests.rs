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
