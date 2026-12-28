use super::{Ratio, SimPrng};

#[test]
fn simprng_fork_is_domain_separated_and_deterministic() {
    let a = SimPrng::from_seed(9001);
    let b = SimPrng::from_seed(9001);
    let mut fa = a.fork("topology");
    let mut fb = b.fork("topology");
    let mut fc = a.fork("workload");
    assert_eq!(fa.next_u64(), fb.next_u64());
    assert_ne!(fa.next_u64(), fc.next_u64());

    let mut w = a.fork("weights");
    let weights = w.enum_weights::<6>(2);
    assert!(weights.iter().filter(|&&x| x > 0).count() >= 2);
    for _ in 0..200 {
        let idx = w.choose_weighted(&weights);
        assert!(weights[idx] > 0);
    }
    assert!(w.chance(Ratio::new(1, 1)));
    assert!(!w.chance(Ratio::new(0, 1)));
}

#[test]
fn simprng_signed_range_and_shuffle_are_bounded() {
    let mut rng = SimPrng::from_seed(42);
    for _ in 0..500 {
        let v = rng.range_i64(-500, 500);
        assert!((-500..=500).contains(&v));
    }
    let mut arr = [0, 1, 2, 3, 4, 5, 6, 7];
    rng.shuffle(&mut arr);
    arr.sort_unstable();
    assert_eq!(arr, [0, 1, 2, 3, 4, 5, 6, 7]);
}
