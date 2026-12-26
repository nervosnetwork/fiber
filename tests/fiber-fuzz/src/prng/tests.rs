use super::{parse_seed_or_sha, ExpiryClock, HotColdPool, Ratio, SimPrng};

#[test]
fn prng_fork_and_weighted_choice_are_deterministic() {
    let mut a = SimPrng::from_seed(12345);
    let mut b = SimPrng::from_seed(12345);
    let mut fa = a.fork("alpha");
    let mut fb = b.fork("alpha");
    let mut fc = a.fork("beta");
    assert_eq!(fa.next_u64(), fb.next_u64());
    assert_ne!(fa.next_u64(), fc.next_u64());

    let w = a.enum_weights::<5>(2);
    assert!(w.iter().filter(|&&x| x > 0).count() >= 2);
    let mut counts = [0usize; 5];
    for _ in 0..1000 {
        counts[a.choose_weighted(&w)] += 1;
    }
    for (i, &weight) in w.iter().enumerate() {
        if weight == 0 {
            assert_eq!(counts[i], 0);
        } else {
            assert!(counts[i] > 0);
        }
    }
}

#[test]
fn expiry_clock_hits_minus_zero_plus_one_boundaries() {
    let mut rng = SimPrng::from_seed(77);
    let mut clock = ExpiryClock::new(1_000);
    let mut tracked = std::collections::BTreeSet::new();
    let mut hit_minus = false;
    let mut hit_exact = false;
    let mut hit_plus = false;
    for i in 0..200u64 {
        let dl = clock.now_ms() + 100 + (i % 17);
        clock.track_deadline(dl);
        tracked.insert(dl);
        let t = clock.advance(&mut rng, 20);
        if tracked.contains(&(t + 1)) {
            hit_minus = true;
        }
        if tracked.contains(&t) {
            hit_exact = true;
        }
        if t > 0 && tracked.contains(&(t - 1)) {
            hit_plus = true;
        }
    }
    assert!(hit_minus && hit_exact && hit_plus);
    assert_eq!(
        parse_seed_or_sha("abcdef0123456789abcdef0123456789abcdef01").unwrap(),
        0xabcd_ef01_2345_6789
    );
    assert!(parse_seed_or_sha("0x+1").is_err());
    assert!(parse_seed_or_sha("0x").is_err());
    let pool = HotColdPool::new(vec![1, 2, 3, 4, 5], 2);
    let hot_hits = (0..500).filter(|_| *pool.pick(&mut rng) <= 2).count();
    assert!(hot_hits > 350);
    assert!(rng.chance(Ratio::new(1, 1)));
    assert!(!rng.chance(Ratio::new(0, 1)));
}
