//! Zero-float deterministic PRNG (`Xoshiro256++`), Lemire unbiased sampling, integer `Ratio`,
//! Groce-style `enum_weights`, hot/cold ID pool, and `ExpiryClock` deadline boundary jumper.

use std::collections::BTreeSet;

use anyhow::{Context, Result};

/// Parse a seed given as a decimal `u64`, `0x`-prefixed hex `u64`, or 40-char hex Git SHA.
pub fn parse_seed_or_sha(raw: &str) -> Result<u64> {
    let s = raw.trim();
    if let Some(hex_str) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        anyhow::ensure!(
            !hex_str.is_empty() && hex_str.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid hex seed {raw}"
        );
        return u64::from_str_radix(hex_str, 16).with_context(|| format!("invalid hex seed {raw}"));
    }
    if s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return u64::from_str_radix(&s[..16], 16)
            .with_context(|| format!("invalid git SHA seed {raw}"));
    }
    s.parse::<u64>()
        .with_context(|| format!("invalid seed {raw} (expected u64, 0xHEX, or 40-char git SHA)"))
}

#[inline]
fn splitmix64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// Exact integer probability `numerator / denominator` (zero floating-point arithmetic).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ratio {
    pub num: u64,
    pub den: u64,
}

impl Ratio {
    pub const fn new(num: u64, den: u64) -> Self {
        assert!(den > 0, "Ratio denominator must be > 0");
        assert!(num <= den, "Ratio numerator must be <= denominator");
        Self { num, den }
    }
}

/// Deterministic zero-float PRNG (`Xoshiro256++`) with domain-separated hierarchical forking
/// and Lemire's nearly-divisionless unbiased range sampling.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SimPrng {
    s: [u64; 4],
}

impl SimPrng {
    pub fn from_seed(mut seed: u64) -> Self {
        let s0 = splitmix64(&mut seed);
        let s1 = splitmix64(&mut seed);
        let s2 = splitmix64(&mut seed);
        let s3 = splitmix64(&mut seed);
        Self {
            s: [s0, s1, s2, s3],
        }
    }

    /// Derive an independent child PRNG from `self` and a domain label (no linear XOR correlation).
    pub fn fork(&mut self, domain: &str) -> Self {
        let mut h = ckb_hash::new_blake2b();
        h.update(b"fiber-sim-prng-fork-v1");
        h.update(&self.next_u64().to_le_bytes());
        h.update(&self.next_u64().to_le_bytes());
        h.update(&(domain.len() as u64).to_le_bytes());
        h.update(domain.as_bytes());
        let mut out = [0u8; 32];
        h.finalize(&mut out);
        let s = [
            u64::from_le_bytes(out[0..8].try_into().unwrap()),
            u64::from_le_bytes(out[8..16].try_into().unwrap()),
            u64::from_le_bytes(out[16..24].try_into().unwrap()),
            u64::from_le_bytes(out[24..32].try_into().unwrap()),
        ];
        if s == [0; 4] {
            Self::from_seed(1)
        } else {
            Self { s }
        }
    }

    #[inline]
    pub fn next_u64(&mut self) -> u64 {
        let result = self.s[0]
            .wrapping_add(self.s[3])
            .rotate_left(23)
            .wrapping_add(self.s[0]);
        let t = self.s[1] << 17;
        self.s[2] ^= self.s[0];
        self.s[3] ^= self.s[1];
        self.s[1] ^= self.s[2];
        self.s[0] ^= self.s[3];
        self.s[2] ^= t;
        self.s[3] = self.s[3].rotate_left(45);
        result
    }

    pub fn fill_bytes(&mut self, dst: &mut [u8]) {
        let mut chunks = dst.chunks_exact_mut(8);
        for chunk in chunks.by_ref() {
            chunk.copy_from_slice(&self.next_u64().to_le_bytes());
        }
        let rem = chunks.into_remainder();
        if !rem.is_empty() {
            let tail = self.next_u64().to_le_bytes();
            rem.copy_from_slice(&tail[..rem.len()]);
        }
    }

    /// Unbiased integer in `[0, bound)` using Lemire's rejection method.
    #[inline]
    pub fn below_u64(&mut self, bound: u64) -> u64 {
        assert!(bound > 0, "below_u64 bound must be > 0");
        let mut x = self.next_u64();
        let mut m = (x as u128) * (bound as u128);
        let mut l = m as u64;
        if l < bound {
            let t = bound.wrapping_neg() % bound;
            while l < t {
                x = self.next_u64();
                m = (x as u128) * (bound as u128);
                l = m as u64;
            }
        }
        (m >> 64) as u64
    }

    #[inline]
    pub fn range_u64(&mut self, lo: u64, hi_inclusive: u64) -> u64 {
        assert!(lo <= hi_inclusive, "invalid range {lo}..={hi_inclusive}");
        let span = hi_inclusive - lo;
        if span == u64::MAX {
            self.next_u64()
        } else {
            lo + self.below_u64(span + 1)
        }
    }

    #[inline]
    pub fn range_usize(&mut self, lo: usize, hi_inclusive: usize) -> usize {
        self.range_u64(lo as u64, hi_inclusive as u64) as usize
    }

    #[inline]
    pub fn index(&mut self, len: usize) -> usize {
        assert!(len > 0, "index len must be > 0");
        self.below_u64(len as u64) as usize
    }

    #[inline]
    pub fn chance(&mut self, ratio: Ratio) -> bool {
        if ratio.num == 0 {
            return false;
        }
        if ratio.num >= ratio.den {
            return true;
        }
        self.below_u64(ratio.den) < ratio.num
    }

    #[inline]
    pub fn bool(&mut self) -> bool {
        (self.next_u64() & 1) == 1
    }

    pub fn shuffle<T>(&mut self, slice: &mut [T]) {
        for i in (1..slice.len()).rev() {
            let j = self.index(i + 1);
            slice.swap(i, j);
        }
    }

    /// Groce-style swarm weight generator: assigns random positive weights to `N` categories,
    /// optionally zeroing out a strict subset (leaving at least `min_active` non-zero) so
    /// individual seeds explore unmasked feature/fault interactions deeply.
    pub fn enum_weights<const N: usize>(&mut self, min_active: usize) -> [u64; N] {
        assert!(N > 0 && min_active >= 1 && min_active <= N);
        let mut weights = [0u64; N];
        let mut active = 0usize;
        for w in &mut weights {
            if self.chance(Ratio::new(3, 4)) {
                *w = self.range_u64(1, 16);
                active += 1;
            }
        }
        while active < min_active {
            let idx = self.index(N);
            if weights[idx] == 0 {
                weights[idx] = self.range_u64(1, 16);
                active += 1;
            }
        }
        weights
    }

    /// Sample an index `0..weights.len()` proportional to integer `weights` (zero floats).
    pub fn choose_weighted(&mut self, weights: &[u64]) -> usize {
        let total: u64 = weights.iter().copied().sum();
        assert!(total > 0, "choose_weighted requires positive total weight");
        let mut pick = self.below_u64(total);
        for (idx, &w) in weights.iter().enumerate() {
            if pick < w {
                return idx;
            }
            pick -= w;
        }
        unreachable!("pick < total")
    }
}

/// TigerBeetle-style hot/cold identifier generator: biases 80% of picks toward a small hot subset
/// to maximize collisions, while still exercising cold/fresh IDs 20% of the time.
#[derive(Clone, Debug)]
pub struct HotColdPool<T> {
    hot: Vec<T>,
    cold: Vec<T>,
}

impl<T: Clone> HotColdPool<T> {
    pub fn new(items: Vec<T>, hot_count: usize) -> Self {
        assert!(!items.is_empty(), "HotColdPool cannot be empty");
        let split = hot_count.clamp(1, items.len());
        let hot = items[..split].to_vec();
        let cold = items[split..].to_vec();
        Self { hot, cold }
    }

    pub fn pick(&self, rng: &mut SimPrng) -> &T {
        if self.cold.is_empty() || rng.chance(Ratio::new(4, 5)) {
            &self.hot[rng.index(self.hot.len())]
        } else {
            &self.cold[rng.index(self.cold.len())]
        }
    }

    pub fn all(&self) -> impl Iterator<Item = &T> {
        self.hot.iter().chain(self.cold.iter())
    }
}

/// Virtual millisecond clock that tracks upcoming deadlines (TLC expiries, ban expiries, bucket
/// refill boundaries) and intentionally jumps to `{deadline - 1, deadline, deadline + 1}` to
/// hammer off-by-one boundary conditions.
#[derive(Clone, Debug)]
pub struct ExpiryClock {
    now_ms: u64,
    deadlines: BTreeSet<u64>,
}

impl ExpiryClock {
    pub fn new(start_ms: u64) -> Self {
        Self {
            now_ms: start_ms,
            deadlines: BTreeSet::new(),
        }
    }

    pub fn now_ms(&self) -> u64 {
        self.now_ms
    }

    pub fn track_deadline(&mut self, deadline_ms: u64) {
        if deadline_ms >= self.now_ms {
            self.deadlines.insert(deadline_ms);
        }
    }

    /// Advance `now_ms` either to a `{-1, 0, +1}` boundary of the next tracked deadline or by a
    /// small random step.
    pub fn advance(&mut self, rng: &mut SimPrng, max_random_step_ms: u64) -> u64 {
        // Drop deadlines already strictly in the past.
        while self
            .deadlines
            .first()
            .is_some_and(|&d| d.saturating_add(1) < self.now_ms)
        {
            self.deadlines.pop_first();
        }
        if let Some(&next_deadline) = self.deadlines.first() {
            if rng.chance(Ratio::new(3, 5)) {
                let target = match rng.below_u64(3) {
                    0 => next_deadline.saturating_sub(1),
                    1 => next_deadline,
                    _ => next_deadline.saturating_add(1),
                };
                if target >= self.now_ms {
                    self.now_ms = target;
                    if target >= next_deadline.saturating_add(1) {
                        self.deadlines.pop_first();
                    }
                    return self.now_ms;
                }
            }
        }
        let step = rng.range_u64(1, max_random_step_ms.max(1));
        self.now_ms = self.now_ms.saturating_add(step);
        self.now_ms
    }
}

#[cfg(test)]
mod tests;
