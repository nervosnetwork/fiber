use std::collections::BTreeSet;

use crate::scenario::faults::metadata_batch_write;
use crate::scenario::{swarm_shared_external_watchtower, swarm_tower_mode};
use crate::tower::TowerMode;

use super::random::{bfs_distance, is_direct_recovery_pair, swarm_clock_skew, ConcurrencyTier};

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

#[test]
fn swarm_samples_shared_external_watchtower_independently_of_tower_mode_and_skew() {
    let combinations: BTreeSet<_> = (0..256)
        .map(|seed| {
            (
                swarm_tower_mode(seed) == TowerMode::External,
                swarm_clock_skew(seed).is_positive(),
                swarm_shared_external_watchtower(seed),
            )
        })
        .collect();

    assert_eq!(combinations.len(), 2 * 2 * 2, "{combinations:?}");
}

#[test]
fn swarm_samples_all_concurrency_tiers_deterministically() {
    let mut tiers = BTreeSet::new();
    for seed in 0..128 {
        let tier = ConcurrencyTier::from_seed(seed);
        assert_eq!(tier, ConcurrencyTier::from_seed(seed));
        tiers.insert(tier as u8);
    }
    assert_eq!(tiers.len(), 4, "all 4 concurrency tiers must be sampled");
}
