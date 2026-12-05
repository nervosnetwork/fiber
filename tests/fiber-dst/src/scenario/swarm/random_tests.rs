use std::collections::BTreeSet;

use crate::scenario::faults::metadata_batch_write;
use crate::scenario::swarm_tower_mode;
use crate::tower::TowerMode;

use super::random::{bfs_distance, is_direct_recovery_pair, swarm_clock_skew};

#[test]
fn indirect_reachability_does_not_prove_a_direct_recovery_probe() {
    let direct_live = BTreeSet::from([(0, 1), (1, 2)]);

    assert_eq!(bfs_distance(3, &direct_live, 0, 2), Some(2));
    assert!(!is_direct_recovery_pair(&direct_live, 0, 2));
}

#[test]
fn swarm_samples_each_tower_skew_and_metadata_combination() {
    let combinations: BTreeSet<_> = (0..128)
        .map(|seed| {
            (
                swarm_tower_mode(seed) == TowerMode::BuiltIn,
                swarm_clock_skew(seed).is_positive(),
                metadata_batch_write(seed) as u8,
            )
        })
        .collect();

    assert_eq!(combinations.len(), 2 * 2 * 4, "{combinations:?}");
}
