use std::collections::BTreeSet;

use super::{SwarmConfig, TopologyFamily};

#[test]
fn swarm_config_explores_all_five_topology_families_and_cache_capacities() {
    let mut families = BTreeSet::new();
    let mut caches = BTreeSet::new();
    let mut clock_kinds = BTreeSet::new();
    let mut saw_zeroed_fault_cat = false;

    for seed in 1..=200u64 {
        let cfg = SwarmConfig::from_seed(seed, 1_700_000_000_000, false);
        families.insert(cfg.topology_family.kind_name());
        caches.insert(cfg.store_channel_cache_capacity);
        for clk in &cfg.node_clocks {
            clock_kinds.insert(clk.kind_name());
        }
        if cfg.active_fault_categories_count() < 8 {
            saw_zeroed_fault_cat = true;
        }
        assert!(cfg.active_fault_categories_count() >= 5);
        assert!(cfg.fiber_overrides.tlc_min_value <= 2_000);
        assert!(cfg.lsp_token_ttl_secs >= 180);
        assert!(matches!(cfg.lsp_max_active_tenants, 2 | 3));
        if matches!(cfg.topology_family, TopologyFamily::Line(2)) {
            let non_crash_deck = cfg.fault_category_weights[1..7]
                .iter()
                .filter(|&&w| w > 0)
                .count();
            assert!(
                non_crash_deck >= 4,
                "Line(2) must keep >=4 non-Crash deck categories active: {:?}",
                cfg.fault_category_weights
            );
        }
        assert!(cfg.wan_min_latency_ms >= 1 && cfg.wan_min_latency_ms <= 25);
        assert!(
            cfg.wan_max_latency_ms >= cfg.wan_min_latency_ms && cfg.wan_max_latency_ms <= 250
        );
        match cfg.topology_family {
            TopologyFamily::Line(n) => assert!((2..=6).contains(&n)),
            TopologyFamily::Star(n) => assert!((4..=8).contains(&n)),
            TopologyFamily::Ring(n) => assert!((4..=8).contains(&n)),
            TopologyFamily::DiamondMesh(n) => assert!((6..=10).contains(&n)),
            TopologyFamily::RandomConnected(n) => assert!((3..=10).contains(&n)),
        }
    }

    assert_eq!(
        families,
        BTreeSet::from(["DiamondMesh", "Line", "RandomConnected", "Ring", "Star"])
    );
    assert_eq!(caches, BTreeSet::from([0, 16, 4096]));
    assert!(clock_kinds.contains("Linear"));
    assert!(clock_kinds.contains("Periodic"));
    assert!(clock_kinds.contains("Step"));
    assert!(clock_kinds.contains("Noisy"));
    assert!(saw_zeroed_fault_cat);
}

#[test]
fn swarm_config_is_strictly_deterministic_per_seed() {
    let a = SwarmConfig::from_seed(9001, 1_700_000_000_000, false);
    let b = SwarmConfig::from_seed(9001, 1_700_000_000_000, false);
    assert_eq!(format!("{a}"), format!("{b}"));
    assert_eq!(a.fault_category_weights, b.fault_category_weights);
    assert_eq!(a.payment_kind_weights, b.payment_kind_weights);
    assert_eq!(a.node_clocks, b.node_clocks);
    for edge_idx in 0..10 {
        assert_eq!(
            a.channel_commitment_delay_epoch(edge_idx),
            b.channel_commitment_delay_epoch(edge_idx)
        );
    }
}

#[test]
fn swarm_config_explores_heterogeneous_valid_commitment_delays() {
    let mut delays = BTreeSet::new();
    for seed in 1..=100u64 {
        let cfg = SwarmConfig::from_seed(seed, 1_700_000_000_000, false);
        for edge_idx in 0..6 {
            let delay = cfg.channel_commitment_delay_epoch(edge_idx);
            if let Some(epoch) = delay {
                assert!(
                    fnn::simulation::tlc_expiry_delay(&epoch)
                        <= cfg.fiber_overrides.tlc_expiry_delta_ms,
                    "sampled delay {epoch:?} must satisfy check_tlc_delta_with_epochs in both debug and release builds"
                );
            }
            delays.insert(delay.map(|e| e.full_value()));
        }
    }
    assert_eq!(
        delays.len(),
        5,
        "expected all 5 heterogeneous commitment delay tiers to be sampled"
    );
}
