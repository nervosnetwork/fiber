//! Bounded exhaustive generator ported from TigerBeetle's `src/testing/exhaustigen.zig`
//! (originally based on matklad's "Generate All the Things").
//!
//! Imperatively enumerates every combination or permutation up to 32 decision points with zero
//! heap allocation.

/// Decision-tree cursor for bounded exhaustive enumeration.
#[derive(Clone, Debug)]
pub struct ExhaustiGen {
    started: bool,
    v: [(u32, u32); 32], // (value, bound)
    p: usize,
    p_max: usize,
}

impl Default for ExhaustiGen {
    fn default() -> Self {
        Self::new()
    }
}

impl ExhaustiGen {
    pub const fn new() -> Self {
        Self {
            started: false,
            v: [(0, 0); 32],
            p: 0,
            p_max: 0,
        }
    }

    /// Advance to the next combination; returns `true` when all combinations have been visited.
    pub fn done(&mut self) -> bool {
        if !self.started {
            self.started = true;
            return false;
        }
        let mut i = self.p_max;
        while i > 0 {
            i -= 1;
            if self.v[i].0 < self.v[i].1 {
                self.v[i].0 += 1;
                self.p_max = i + 1;
                self.p = 0;
                return false;
            }
        }
        true
    }

    fn gen(&mut self, bound: u32) -> u32 {
        assert!(
            self.p < self.v.len(),
            "ExhaustiGen exceeded maximum decision depth of {}",
            self.v.len()
        );
        if self.p == self.p_max {
            self.v[self.p] = (0, 0);
            self.p_max += 1;
        }
        let idx = self.p;
        self.p += 1;
        self.v[idx].1 = bound;
        self.v[idx].0
    }

    /// Generate an integer in `0..=bound`.
    pub fn int_inclusive(&mut self, bound: u32) -> u32 {
        self.gen(bound)
    }

    /// Generate an integer in `min..=max`.
    pub fn range_inclusive(&mut self, min: u32, max: u32) -> u32 {
        assert!(min <= max, "range_inclusive min {min} > max {max}");
        min + self.int_inclusive(max - min)
    }

    /// Generate a valid slice index `0..len`.
    pub fn index(&mut self, len: usize) -> usize {
        assert!(len > 0, "ExhaustiGen::index requires len > 0");
        self.int_inclusive((len - 1) as u32) as usize
    }

    /// Enumerate `false` then `true`.
    pub fn bool(&mut self) -> bool {
        self.int_inclusive(1) == 1
    }

    /// Enumerate all `slice.len()!` permutations of `slice` in place (Fisher-Yates).
    pub fn shuffle<T>(&mut self, slice: &mut [T]) {
        for i in 0..slice.len() {
            let j = self.int_inclusive(i as u32) as usize;
            slice.swap(i, j);
        }
    }
}

#[cfg(test)]
mod tests;
