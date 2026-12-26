//! Zero-float continuous per-node simulated clock models (`NodeSimClock`).
//!
//! Upgrades static `NODE_CLOCK_SKEW_MS` to continuous integer-only clock models:
//! - `Offset`: fixed constant skew (backward-compatible with explicit `set_node_clock_skew`)
//! - `Linear`: continuous ppm drift (`drift_ppm` parts-per-million relative to anchor)
//! - `Periodic`: integer triangle-wave periodic oscillation (zero floats)
//! - `Step`: sudden NTP step jump at `step_at_ms`
//! - `Noisy`: deterministic per-bucket bounded clock jitter

use crate::prng::SimPrng;

#[cfg(test)]
mod tests;

/// Continuous deterministic per-node clock skew model (zero floating-point arithmetic).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NodeSimClock {
    /// Constant millisecond skew (backward-compatible with explicit fixture skews).
    Offset(i64),
    /// Linear crystal drift in parts per million (`drift_ppm` in e.g. `-500..=+500`, where
    /// `+500 ppm` adds +0.5ms per second of elapsed virtual time).
    Linear {
        anchor_ms: u64,
        base_skew_ms: i64,
        drift_ppm: i64,
    },
    /// Deterministic integer triangle wave oscillating within `[-amplitude_ms, +amplitude_ms]`
    /// with period `period_ms >= 4`.
    Periodic {
        anchor_ms: u64,
        base_skew_ms: i64,
        amplitude_ms: i64,
        period_ms: u64,
    },
    /// Discrete NTP step jump taking effect once `unskewed_ms >= step_at_ms`.
    Step {
        base_skew_ms: i64,
        step_at_ms: u64,
        step_delta_ms: i64,
    },
    /// Bounded deterministic per-bucket clock noise (`[-max_jitter_ms, +max_jitter_ms]`).
    Noisy {
        base_skew_ms: i64,
        max_jitter_ms: i64,
        bucket_ms: u64,
        seed: u64,
    },
}

impl NodeSimClock {
    /// Short stable label for coverage telemetry and startup config banners.
    pub(crate) const fn kind_name(&self) -> &'static str {
        match self {
            Self::Offset(_) => "Offset",
            Self::Linear { .. } => "Linear",
            Self::Periodic { .. } => "Periodic",
            Self::Step { .. } => "Step",
            Self::Noisy { .. } => "Noisy",
        }
    }

    /// Evaluate the millisecond clock skew at global `unskewed_ms` using pure integer math.
    pub(crate) fn skew_at(&self, unskewed_ms: u64) -> i64 {
        match *self {
            Self::Offset(skew) => skew,
            Self::Linear {
                anchor_ms,
                base_skew_ms,
                drift_ppm,
            } => {
                let elapsed = (unskewed_ms as i128) - (anchor_ms as i128);
                let drift = elapsed.saturating_mul(drift_ppm as i128) / 1_000_000;
                base_skew_ms.saturating_add(drift.clamp(i64::MIN as i128, i64::MAX as i128) as i64)
            }
            Self::Periodic {
                anchor_ms,
                base_skew_ms,
                amplitude_ms,
                period_ms,
            } => {
                // Quantize to an exact multiple of 4ms so all 4 quarter-cycles have equal length
                // and the triangle wave stays strictly continuous & bounded within [-amp, +amp].
                let quarter = (period_ms / 4).max(1) as i128;
                let period = quarter * 4;
                let half = quarter * 2;
                let delta = (unskewed_ms as i128) - (anchor_ms as i128);
                let phase = delta.rem_euclid(period);
                let amp = amplitude_ms.unsigned_abs() as i128;
                // Integer triangle wave in [-amp, +amp]: 0 -> +amp -> 0 -> -amp -> 0
                let wave = if phase < quarter {
                    (amp * phase) / quarter
                } else if phase < half + quarter {
                    amp - (amp * (phase - quarter)) / quarter
                } else {
                    -amp + (amp * (phase - (half + quarter))) / quarter
                };
                base_skew_ms.saturating_add(wave.clamp(i64::MIN as i128, i64::MAX as i128) as i64)
            }
            Self::Step {
                base_skew_ms,
                step_at_ms,
                step_delta_ms,
            } => {
                if unskewed_ms >= step_at_ms {
                    base_skew_ms.saturating_add(step_delta_ms)
                } else {
                    base_skew_ms
                }
            }
            Self::Noisy {
                base_skew_ms,
                max_jitter_ms,
                bucket_ms,
                seed,
            } => {
                let cap = max_jitter_ms.unsigned_abs();
                if cap == 0 {
                    return base_skew_ms;
                }
                let bucket = unskewed_ms / bucket_ms.max(1);
                let mut z = seed ^ bucket.wrapping_mul(0x9E37_79B9_7F4A_7C15);
                z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
                z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
                z ^= z >> 31;
                let span = cap.saturating_mul(2).saturating_add(1);
                let offset = (z % span) as i128 - (cap as i128);
                base_skew_ms.saturating_add(offset as i64)
            }
        }
    }

    /// Sample a bounded realistic continuous clock model for one swarm node.
    /// Bounds keep skew within safe TLC/gossip tolerance while still creating genuine cross-node
    /// timestamp skew, crystal drift, NTP steps, and jitter.
    pub(crate) fn sample_for_node(rng: &mut SimPrng, anchor_ms: u64, node_index: usize) -> Self {
        let base_skew_ms = rng.range_i64(-15_000, 15_000);
        match rng.below_u64(4) {
            0 => Self::Linear {
                anchor_ms,
                base_skew_ms,
                // +/- 2_500 ppm (2.5ms drift per second) -> noticeable drift within a 60s sim.
                drift_ppm: rng.range_i64(-2_500, 2_500),
            },
            1 => Self::Periodic {
                anchor_ms,
                base_skew_ms,
                amplitude_ms: rng.range_i64(500, 8_000),
                period_ms: rng.range_u64(4_000, 40_000),
            },
            2 => Self::Step {
                base_skew_ms,
                step_at_ms: anchor_ms.saturating_add(rng.range_u64(2_000, 45_000)),
                step_delta_ms: rng.range_i64(-25_000, 25_000),
            },
            _ => Self::Noisy {
                base_skew_ms,
                max_jitter_ms: rng.range_i64(200, 3_000),
                bucket_ms: rng.range_u64(250, 2_000),
                seed: rng.next_u64() ^ (node_index as u64).wrapping_mul(0x517C_C1B7_2722_0A95),
            },
        }
    }
}
