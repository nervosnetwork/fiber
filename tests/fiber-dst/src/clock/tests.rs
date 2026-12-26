use super::NodeSimClock;

#[test]
fn linear_periodic_step_noisy_clocks_are_deterministic_and_bounded() {
    let lin = NodeSimClock::Linear {
        anchor_ms: 1_000,
        base_skew_ms: 100,
        drift_ppm: 1_000, // +1ms per second
    };
    assert_eq!(lin.skew_at(1_000), 100);
    assert_eq!(lin.skew_at(11_000), 110);

    let per = NodeSimClock::Periodic {
        anchor_ms: 0,
        base_skew_ms: 0,
        amplitude_ms: 1_000,
        period_ms: 4_000,
    };
    assert_eq!(per.skew_at(0), 0);
    assert_eq!(per.skew_at(1_000), 1_000);
    assert_eq!(per.skew_at(2_000), 0);
    assert_eq!(per.skew_at(3_000), -1_000);
    assert_eq!(per.skew_at(4_000), 0);

    let step = NodeSimClock::Step {
        base_skew_ms: 500,
        step_at_ms: 10_000,
        step_delta_ms: -2_000,
    };
    assert_eq!(step.skew_at(9_999), 500);
    assert_eq!(step.skew_at(10_000), -1_500);

    let noisy = NodeSimClock::Noisy {
        base_skew_ms: 0,
        max_jitter_ms: 500,
        bucket_ms: 100,
        seed: 77,
    };
    let a = noisy.skew_at(550);
    let b = noisy.skew_at(550);
    assert_eq!(a, b);
    assert!((-500..=500).contains(&a));
}

#[test]
fn linear_and_periodic_handle_backward_clock_steps_and_odd_periods() {
    // Linear clock continues drifting symmetrically when unskewed_ms < anchor_ms.
    let lin = NodeSimClock::Linear {
        anchor_ms: 10_000,
        base_skew_ms: 100,
        drift_ppm: 1_000, // +1ms per second
    };
    assert_eq!(lin.skew_at(8_000), 98);
    assert_eq!(lin.skew_at(10_000), 100);
    assert_eq!(lin.skew_at(12_000), 102);

    // Odd period_ms (7ms and 4_003ms) never overshoot [-amp, +amp] and wrap continuously across anchor_ms.
    for period_ms in [4, 7, 4_003] {
        let per = NodeSimClock::Periodic {
            anchor_ms: 10_000,
            base_skew_ms: 0,
            amplitude_ms: 1_000,
            period_ms,
        };
        for t in 9_980..=10_040 {
            let v = per.skew_at(t);
            assert!(
                (-1_000..=1_000).contains(&v),
                "period={period_ms} t={t} skew={v} out of [-1000, 1000]"
            );
        }
        // Negative delta before anchor_ms must not clamp flat to 0.
        let before: Vec<i64> = (9_990..10_000).map(|t| per.skew_at(t)).collect();
        assert!(
            before.iter().any(|&v| v != 0),
            "period={period_ms} clamped flat before anchor: {before:?}"
        );
    }
}
