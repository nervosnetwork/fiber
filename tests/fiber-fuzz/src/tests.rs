use crate::{
    channel_v2, gossip_policy, graph_router, run_canary_fuzz, run_smoke_suite, store_index,
    watchtower_reconcile,
};

#[test]
fn canary_fuzzer_always_fails_closed() {
    for seed in [1u64, 42, 9001] {
        let err = run_canary_fuzz(seed, 100).expect_err("canary must fail");
        assert!(
            err.to_string().contains("CANARY_PLANTED_BUG_CAUGHT"),
            "unexpected canary error: {err}"
        );
    }
}

#[test]
fn all_five_micro_fuzzers_are_deterministic_across_repeated_runs() {
    let seed = 2026;
    assert_eq!(
        channel_v2::run_channel_v2_fuzz(seed, 500).unwrap(),
        channel_v2::run_channel_v2_fuzz(seed, 500).unwrap()
    );
    assert_eq!(
        gossip_policy::run_gossip_policy_fuzz(seed, 1000).unwrap(),
        gossip_policy::run_gossip_policy_fuzz(seed, 1000).unwrap()
    );
    assert_eq!(
        graph_router::run_graph_router_fuzz(seed, 250).unwrap(),
        graph_router::run_graph_router_fuzz(seed, 250).unwrap()
    );
    assert_eq!(
        watchtower_reconcile::run_watchtower_reconcile_fuzz(seed, 250).unwrap(),
        watchtower_reconcile::run_watchtower_reconcile_fuzz(seed, 250).unwrap()
    );
    assert_eq!(
        store_index::run_store_index_fuzz(seed, 400).unwrap(),
        store_index::run_store_index_fuzz(seed, 400).unwrap()
    );
}

#[test]
fn smoke_suite_completes_cleanly() {
    let outcomes = run_smoke_suite(42).unwrap();
    assert_eq!(outcomes.len(), 5);
    for o in outcomes {
        assert_eq!(o.digest.len(), 64);
    }
}

#[test]
fn all_five_micro_fuzzers_pass_anti_vacuity_across_diverse_seeds() {
    for seed in 1..=8u64 {
        channel_v2::run_channel_v2_fuzz(seed, 300).unwrap();
        gossip_policy::run_gossip_policy_fuzz(seed, 300).unwrap();
        graph_router::run_graph_router_fuzz(seed, 300).unwrap();
        watchtower_reconcile::run_watchtower_reconcile_fuzz(seed, 300).unwrap();
        store_index::run_store_index_fuzz(seed, 300).unwrap();
    }
}
