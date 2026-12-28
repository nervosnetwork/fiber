use std::collections::BTreeSet;

use super::{AmountRegime, TrafficRegime, WorkloadEngine};

#[test]
fn workload_engine_switches_markov_regimes_respects_budget_and_is_deterministic() {
    let pairs = vec![(0, 1), (1, 2), (2, 3), (3, 0), (0, 2), (1, 3)];
    let weights = [4, 4, 2, 2, 1];
    let mut a = WorkloadEngine::new(2026, pairs.clone(), weights, 50, 6);
    let mut b = WorkloadEngine::new(2026, pairs, weights, 50, 6);

    let mut saw_idle = false;
    let mut saw_burst = false;
    let mut seq_a = Vec::new();
    let mut seq_b = Vec::new();
    for tick in 0..200 {
        let oa = a.next_tick_orders(|_, _| Some(10_000_000));
        let ob = b.next_tick_orders(|_, _| Some(10_000_000));
        assert_eq!(oa, ob);
        if a.regime() == TrafficRegime::Idle {
            saw_idle = true;
        } else {
            saw_burst = true;
        }
        seq_a.extend(oa);
        seq_b.extend(ob);
        let ca = a.maybe_propose_churn(tick, 6, 2, 4);
        let cb = b.maybe_propose_churn(tick, 6, 2, 4);
        assert_eq!(ca, cb);
    }
    assert!(saw_idle && saw_burst);
    assert!(a.regime_transitions() > 0);
    assert_eq!(a.emitted_payments(), 50);
    assert!(a.is_exhausted());
    assert!(a.churn_actions_emitted() > 0);
    assert_eq!(seq_a, seq_b);
}

#[test]
fn workload_engine_samples_all_multimodal_boundary_amount_regimes() {
    let pairs = vec![(0, 1), (1, 2), (2, 3)];
    let weights = [4, 4, 2, 2, 1];
    let mut engine = WorkloadEngine::new(7777, pairs, weights, 200, 8);
    let mut regimes = BTreeSet::new();
    for _ in 0..200 {
        for spec in engine.next_tick_orders(|_, _| Some(100_000_000_000)) {
            regimes.insert(format!("{:?}", spec.amount_regime));
        }
    }
    for expected in [
        AmountRegime::Dust,
        AmountRegime::StandardSmall,
        AmountRegime::SubOccupiedCap,
        AmountRegime::AtOccupiedCap,
        AmountRegime::AboveOccupiedCap,
    ] {
        assert!(
            regimes.contains(&format!("{expected:?}")),
            "missing multimodal amount regime {expected:?}; observed={regimes:?}"
        );
    }
}
