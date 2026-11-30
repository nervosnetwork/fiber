use std::collections::BTreeSet;

use super::random::{bfs_distance, is_direct_recovery_pair};

#[test]
fn indirect_reachability_does_not_prove_a_direct_recovery_probe() {
    let direct_live = BTreeSet::from([(0, 1), (1, 2)]);

    assert_eq!(bfs_distance(3, &direct_live, 0, 2), Some(2));
    assert!(!is_direct_recovery_pair(&direct_live, 0, 2));
}
