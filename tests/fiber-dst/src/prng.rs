//! Zero-float deterministic PRNG (`Xoshiro256++`) with domain-separated `fork()`, Lemire
//! unbiased sampling, integer `Ratio`, Groce-style `enum_weights`, and hot/cold ID pool.

use rand::RngCore;

#[cfg(test)]
mod tests;

#[inline]
fn splitmix64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// Exact integer probability `num / den` (zero floating-point arithmetic).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Ratio {
    pub(crate) num: u64,
    pub(crate) den: u64,
}

impl Ratio {
    pub(crate) const fn new(num: u64, den: u64) -> Self {
        assert!(den > 0, "Ratio denominator must be > 0");
        Self { num, den }
    }
}

/// Zero-float deterministic `Xoshiro256++` PRNG with cryptographic domain separation via blake2b.
#[derive(Clone, Debug)]
pub(crate) struct SimPrng {
    s: [u64; 4],
}

impl SimPrng {
    /// Seed via `splitmix64` expansion so small sequential seeds (`1, 2, 3`) produce independent
    /// full-entropy 256-bit states.
    pub(crate) fn from_seed(seed: u64) -> Self {
        let mut x = seed;
        let mut s = [
            splitmix64(&mut x),
            splitmix64(&mut x),
            splitmix64(&mut x),
            splitmix64(&mut x),
        ];
        if s == [0; 4] {
            s[0] = 0x9E37_79B9_7F4A_7C15;
        }
        Self { s }
    }

    /// Derive an independent child PRNG from `(self, domain)` using blake2b-256 without mutating
    /// or linearly correlating with `self` (eliminates `seed ^ 0x...` collisions).
    pub(crate) fn fork(&self, domain: &str) -> Self {
        let mut hasher = ckb_hash::new_blake2b();
        hasher.update(b"fiber-dst-simprng-fork-v1:");
        for word in self.s {
            hasher.update(&word.to_le_bytes());
        }
        hasher.update(&(domain.len() as u64).to_le_bytes());
        hasher.update(domain.as_bytes());
        let mut out = [0u8; 32];
        hasher.finalize(&mut out);
        let mut s = [
            u64::from_le_bytes(out[0..8].try_into().unwrap()),
            u64::from_le_bytes(out[8..16].try_into().unwrap()),
            u64::from_le_bytes(out[16..24].try_into().unwrap()),
            u64::from_le_bytes(out[24..32].try_into().unwrap()),
        ];
        if s == [0; 4] {
            s[0] = 0x9E37_79B9_7F4A_7C15;
        }
        Self { s }
    }

    #[inline]
    pub(crate) fn next_u64(&mut self) -> u64 {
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

    /// Lemire's nearly-divisionless unbiased sampling in `[0, bound)`.
    pub(crate) fn below_u64(&mut self, bound: u64) -> u64 {
        assert!(bound > 0, "below_u64 bound must be > 0");
        let mut m = (self.next_u64() as u128) * (bound as u128);
        let mut l = m as u64;
        if l < bound {
            let threshold = bound.wrapping_neg() % bound;
            while l < threshold {
                m = (self.next_u64() as u128) * (bound as u128);
                l = m as u64;
            }
        }
        (m >> 64) as u64
    }

    /// Inclusive range `[lo, hi]`.
    pub(crate) fn range_u64(&mut self, lo: u64, hi: u64) -> u64 {
        assert!(lo <= hi, "range_u64 requires lo <= hi ({lo} > {hi})");
        let span = hi - lo;
        if span == u64::MAX {
            self.next_u64()
        } else {
            lo + self.below_u64(span + 1)
        }
    }

    /// Inclusive signed range `[lo, hi]`.
    pub(crate) fn range_i64(&mut self, lo: i64, hi: i64) -> i64 {
        assert!(lo <= hi, "range_i64 requires lo <= hi ({lo} > {hi})");
        let span = lo.abs_diff(hi);
        let off = if span == u64::MAX {
            self.next_u64()
        } else {
            self.below_u64(span + 1)
        };
        lo.wrapping_add_unsigned(off)
    }

    /// Inclusive `usize` range `[lo, hi]`.
    pub(crate) fn range_usize(&mut self, lo: usize, hi: usize) -> usize {
        self.range_u64(lo as u64, hi as u64) as usize
    }

    /// Unbiased index in `[0, len)`.
    pub(crate) fn index(&mut self, len: usize) -> usize {
        assert!(len > 0, "index requires non-empty slice");
        self.below_u64(len as u64) as usize
    }

    /// Exact integer probability check (`true` with probability `ratio.num / ratio.den`).
    pub(crate) fn chance(&mut self, ratio: Ratio) -> bool {
        if ratio.num == 0 {
            return false;
        }
        if ratio.num >= ratio.den {
            return true;
        }
        self.below_u64(ratio.den) < ratio.num
    }

    pub(crate) fn bool(&mut self) -> bool {
        (self.next_u64() >> 63) == 1
    }

    /// Groce-style swarm weight generator: randomly disables (weight = 0) a subset of categories
    /// while guaranteeing at least `min_active` categories stay enabled with random weights `1..=16`.
    pub(crate) fn enum_weights<const N: usize>(&mut self, min_active: usize) -> [u64; N] {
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
    pub(crate) fn choose_weighted(&mut self, weights: &[u64]) -> usize {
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

    /// Deterministic Fisher-Yates shuffle.
    pub(crate) fn shuffle<T>(&mut self, slice: &mut [T]) {
        for i in (1..slice.len()).rev() {
            let j = self.index(i + 1);
            slice.swap(i, j);
        }
    }

    /// Pick one element uniformly at random.
    #[allow(dead_code)]
    pub(crate) fn choose<'a, T>(&mut self, slice: &'a [T]) -> Option<&'a T> {
        (!slice.is_empty()).then(|| &slice[self.index(slice.len())])
    }

    /// Produce a deterministic fixed-size byte array.
    pub(crate) fn random_array<const N: usize>(&mut self) -> [u8; N] {
        let mut out = [0u8; N];
        self.fill_bytes(&mut out);
        out
    }
}

impl RngCore for SimPrng {
    fn next_u32(&mut self) -> u32 {
        (self.next_u64() >> 32) as u32
    }

    fn next_u64(&mut self) -> u64 {
        SimPrng::next_u64(self)
    }

    fn fill_bytes(&mut self, dest: &mut [u8]) {
        let mut chunks = dest.chunks_exact_mut(8);
        for chunk in &mut chunks {
            chunk.copy_from_slice(&self.next_u64().to_le_bytes());
        }
        let rem = chunks.into_remainder();
        if !rem.is_empty() {
            let tail = self.next_u64().to_le_bytes();
            rem.copy_from_slice(&tail[..rem.len()]);
        }
    }
}
