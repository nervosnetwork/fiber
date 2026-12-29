//! Deterministic collection aliases for simulation builds.
//!
//! Under `#[cfg(not(feature = "simulation"))]`, [`HashMap`] and [`HashSet`] are
//! direct re-exports of `std::collections::{HashMap, HashSet}` (preserving
//! default `RandomState` HashDoS resistance with zero runtime overhead).
//!
//! Under `#[cfg(feature = "simulation")]`, [`HashMap`] and [`HashSet`] use a
//! fixed-seed 64-bit FNV-1a [`std::hash::BuildHasher`] so iteration order is
//! completely deterministic across processes and platforms.

#[cfg(not(feature = "simulation"))]
pub type HashMap<K, V> = std::collections::HashMap<K, V>;

#[cfg(not(feature = "simulation"))]
pub type HashSet<T> = std::collections::HashSet<T>;

#[cfg(feature = "simulation")]
mod deterministic {
    use std::hash::{BuildHasher, Hasher};

    /// Fixed-seed 64-bit FNV-1a hasher for deterministic simulation runs.
    #[derive(Clone, Copy, Debug)]
    pub struct DeterministicHasher(u64);

    impl Hasher for DeterministicHasher {
        #[inline]
        fn finish(&self) -> u64 {
            self.0
        }

        #[inline]
        fn write(&mut self, bytes: &[u8]) {
            let mut hash = self.0;
            for &byte in bytes {
                hash ^= u64::from(byte);
                hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
            }
            self.0 = hash;
        }
    }

    /// `BuildHasher` producing [`DeterministicHasher`] with a fixed seed.
    #[derive(Clone, Copy, Debug, Default)]
    pub struct DeterministicBuildHasher;

    impl BuildHasher for DeterministicBuildHasher {
        type Hasher = DeterministicHasher;

        #[inline]
        fn build_hasher(&self) -> Self::Hasher {
            DeterministicHasher(0xcbf2_9ce4_8422_2325)
        }
    }

    /// Deterministic `HashMap` alias active under `feature = "simulation"`.
    pub type HashMap<K, V> = std::collections::HashMap<K, V, DeterministicBuildHasher>;

    /// Deterministic `HashSet` alias active under `feature = "simulation"`.
    pub type HashSet<T> = std::collections::HashSet<T, DeterministicBuildHasher>;
}

#[cfg(feature = "simulation")]
pub use deterministic::{DeterministicBuildHasher, DeterministicHasher, HashMap, HashSet};

/// Construct an empty [`HashMap`]. Works identically under both standard and
/// `simulation` builds.
#[inline]
pub fn new_hash_map<K, V>() -> HashMap<K, V> {
    HashMap::default()
}

/// Construct an empty [`HashMap`] with at least the specified capacity.
#[inline]
pub fn hash_map_with_capacity<K, V>(capacity: usize) -> HashMap<K, V> {
    HashMap::with_capacity_and_hasher(capacity, Default::default())
}

/// Construct an empty [`HashSet`]. Works identically under both standard and
/// `simulation` builds.
#[inline]
pub fn new_hash_set<T>() -> HashSet<T> {
    HashSet::default()
}

/// Construct an empty [`HashSet`] with at least the specified capacity.
#[inline]
pub fn hash_set_with_capacity<T>(capacity: usize) -> HashSet<T> {
    HashSet::with_capacity_and_hasher(capacity, Default::default())
}

#[cfg(test)]
mod tests;
