//! Small-world exhaustive choice generator modeled after TigerBeetle's `exhaustigen.zig`.
//!
//! `Exhaustigen` deterministically enumerates every reachable combination of choices made inside a
//! `while !g.done() { ... }` loop, including nested data-dependent branches where later choices
//! depend on earlier ones. It uses a fixed-size stack with zero heap allocations.

/// Maximum number of nested choices tracked in a single iteration.
pub const MAX_CHOICE_DEPTH: usize = 64;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Choice {
    value: u32,
    max_inclusive: u32,
}

/// Deterministic small-world exhaustive generator.
///
/// # Example
/// ```ignore
/// let mut g = Exhaustigen::new();
/// while !g.done() {
///     let branch = g.gen_bool();
///     let value = if branch { g.gen_int(2) } else { g.gen_int(1) };
///     // visits: (false, 0), (false, 1), (true, 0), (true, 1), (true, 2)
/// }
/// ```
#[derive(Clone, Debug)]
pub struct Exhaustigen {
    choices: [Choice; MAX_CHOICE_DEPTH],
    depth: usize,
    len: usize,
    started: bool,
    exhausted: bool,
    iterations: u64,
}

impl Default for Exhaustigen {
    fn default() -> Self {
        Self::new()
    }
}

impl Exhaustigen {
    /// Creates a fresh exhaustive generator ready to enter its first iteration.
    pub fn new() -> Self {
        Self {
            choices: [Choice::default(); MAX_CHOICE_DEPTH],
            depth: 0,
            len: 0,
            started: false,
            exhausted: false,
            iterations: 0,
        }
    }

    /// Advances to the next unexplored combination of choices.
    ///
    /// Returns `false` on the first call and while unexplored branches remain.
    /// Returns `true` once all reachable combinations have been exhausted (and stays `true` on
    /// subsequent calls).
    pub fn done(&mut self) -> bool {
        if self.exhausted {
            return true;
        }

        if !self.started {
            self.started = true;
            self.depth = 0;
            self.iterations = 1;
            return false;
        }

        // Discard any choices beyond what the previous iteration actually consumed.
        self.len = self.depth;

        while self.len > 0 {
            let top = &mut self.choices[self.len - 1];
            if top.value < top.max_inclusive {
                top.value += 1;
                self.depth = 0;
                self.iterations += 1;
                return false;
            }
            self.len -= 1;
        }

        self.exhausted = true;
        true
    }

    /// Enumerates `false` then `true`.
    pub fn gen_bool(&mut self) -> bool {
        self.gen_int(1) != 0
    }

    /// Enumerates every integer in `0..=max_inclusive`.
    pub fn gen_int(&mut self, max_inclusive: u32) -> u32 {
        assert!(
            self.started && !self.exhausted,
            "Exhaustigen::gen_int called outside an active `while !g.done()` loop"
        );
        assert!(
            self.depth < MAX_CHOICE_DEPTH,
            "Exhaustigen exceeded maximum choice depth ({MAX_CHOICE_DEPTH})"
        );

        let value = if self.depth < self.len {
            let slot = self.choices[self.depth];
            assert_eq!(
                slot.max_inclusive, max_inclusive,
                "Exhaustigen choice bound changed nondeterministically at depth {} \
                 (expected {}, got {})",
                self.depth, slot.max_inclusive, max_inclusive
            );
            slot.value
        } else {
            self.choices[self.depth] = Choice {
                value: 0,
                max_inclusive,
            };
            self.len = self.depth + 1;
            0
        };

        self.depth += 1;
        value
    }

    /// Enumerates every integer in `min_inclusive..=max_inclusive`.
    ///
    /// Panics if `min_inclusive > max_inclusive`.
    pub fn gen_int_range(&mut self, min_inclusive: u32, max_inclusive: u32) -> u32 {
        assert!(
            min_inclusive <= max_inclusive,
            "Exhaustigen::gen_int_range requires min_inclusive ({min_inclusive}) <= max_inclusive ({max_inclusive})"
        );
        let span = max_inclusive - min_inclusive;
        min_inclusive + self.gen_int(span)
    }

    /// Enumerates every index in `0..len`.
    ///
    /// Panics if `len == 0` or `len - 1 > u32::MAX as usize`.
    pub fn gen_index(&mut self, len: usize) -> usize {
        assert!(len > 0, "Exhaustigen::gen_index requires len > 0");
        let max_inclusive =
            u32::try_from(len - 1).expect("Exhaustigen::gen_index length exceeds u32::MAX + 1");
        self.gen_int(max_inclusive) as usize
    }

    /// Returns the number of iterations entered so far (equals total visited states once `done()`).
    pub fn iterations(&self) -> u64 {
        self.iterations
    }
}
