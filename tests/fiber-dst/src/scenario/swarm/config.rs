//! True Groce-style `SwarmConfig` derived deterministically from a single `seed` via zero-float
//! `SimPrng`.
//!
//! Randomizes topology family (`Line`, `Star`, `Ring`, `DiamondMesh`, `RandomConnected` across
//! `2..=10` nodes), `FiberConfig` / `LspConfig` parameters, WAN link latency & base drop physics,
//! continuous per-node `NodeSimClock` profiles, and Groce `enum_weights` fault/payment subsets.

use std::cell::Cell;
use std::fmt;

use anyhow::{bail, ensure, Result};

use crate::clock::NodeSimClock;
use crate::host::NAMES;
use crate::prng::{Ratio, SimPrng};

#[cfg(test)]
mod tests;

/// Controls how many specialized tail probes execute at the end of a continuous Swarm run.
///
/// - [`ProbeBudget::Full`]: runs every eligible tail probe in canonical registry order (default
///   for `corpus` and standalone `random`).
/// - [`ProbeBudget::Fast`]: deterministically samples `sample_count` eligible tail probes per
///   seed from a dedicated `SimPrng` fork so multi-seed `sweep` runs achieve high throughput
///   while covering the entire tail-probe registry across seeds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbeBudget {
    /// Execute every eligible tail probe in canonical order.
    Full,
    /// Deterministically sample `sample_count` eligible tail probes per seed.
    Fast {
        /// Number of eligible tail probes sampled per seed (must be >= 1).
        sample_count: usize,
    },
}

impl ProbeBudget {
    /// Default per-seed tail-probe sample count for `ProbeBudget::Fast` (used by `sweep`).
    pub const DEFAULT_FAST_SAMPLE_COUNT: usize = 5;

    /// Construct the default `Fast` budget (`sample_count = 5`).
    pub const fn fast_default() -> Self {
        Self::Fast {
            sample_count: Self::DEFAULT_FAST_SAMPLE_COUNT,
        }
    }

    /// Parse a CLI `--probe-budget` value (`fast`, `fast:N`, or `full`).
    pub fn parse(raw: &str) -> Result<Self> {
        let trimmed = raw.trim();
        if trimmed.eq_ignore_ascii_case("full") {
            return Ok(Self::Full);
        }
        if trimmed.eq_ignore_ascii_case("fast") {
            return Ok(Self::fast_default());
        }
        if let Some(rest) = trimmed
            .strip_prefix("fast:")
            .or_else(|| trimmed.strip_prefix("FAST:"))
        {
            let sample_count: usize = rest
                .parse()
                .map_err(|_| anyhow::anyhow!("invalid --probe-budget sample count '{rest}'"))?;
            let budget = Self::Fast { sample_count };
            budget.validate()?;
            return Ok(budget);
        }
        bail!("invalid --probe-budget '{raw}'; expected 'fast', 'fast:N', or 'full'")
    }

    /// Validate that the budget is well-formed (e.g., `Fast` has `sample_count >= 1`).
    pub fn validate(self) -> Result<()> {
        if let Self::Fast { sample_count } = self {
            ensure!(
                sample_count > 0,
                "ProbeBudget::Fast requires sample_count >= 1, got 0"
            );
        }
        Ok(())
    }

    /// Canonical CLI representation (`full`, `fast`, or `fast:N`).
    pub fn cli_value(self) -> String {
        match self {
            Self::Full => "full".to_owned(),
            Self::Fast {
                sample_count: Self::DEFAULT_FAST_SAMPLE_COUNT,
            } => "fast".to_owned(),
            Self::Fast { sample_count } => format!("fast:{sample_count}"),
        }
    }
}

thread_local! {
    static PROBE_BUDGET_OVERRIDE: Cell<ProbeBudget> = const { Cell::new(ProbeBudget::Full) };
}

/// Run `f` with a specific [`ProbeBudget`] active for all `Scenario::Random` invocations on the
/// current thread.
pub fn with_probe_budget<R>(budget: ProbeBudget, f: impl FnOnce() -> R) -> R {
    struct Guard(ProbeBudget);
    impl Drop for Guard {
        fn drop(&mut self) {
            PROBE_BUDGET_OVERRIDE.set(self.0);
        }
    }
    let prev = PROBE_BUDGET_OVERRIDE.replace(budget);
    let _guard = Guard(prev);
    f()
}

pub(crate) fn current_probe_budget() -> ProbeBudget {
    PROBE_BUDGET_OVERRIDE.get()
}

/// Multi-family peer graph topology selected deterministically from `seed`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TopologyFamily {
    /// Linear chain `0-1-...-(n-1)` (`2..=6` nodes).
    Line(usize),
    /// Hub-and-spoke star (`4..=8` nodes, hub at index 0).
    Star(usize),
    /// Cycle ring `0-1-...-(n-1)-0` (`4..=8` nodes).
    Ring(usize),
    /// Diamond 4-node core + mesh expansion (`6..=10` nodes).
    DiamondMesh(usize),
    /// Random connected spanning tree + extra chords (`3..=10` nodes).
    RandomConnected(usize),
}

impl TopologyFamily {
    pub(crate) const fn node_count(self) -> usize {
        match self {
            Self::Line(n)
            | Self::Star(n)
            | Self::Ring(n)
            | Self::DiamondMesh(n)
            | Self::RandomConnected(n) => n,
        }
    }

    pub(crate) const fn kind_name(self) -> &'static str {
        match self {
            Self::Line(_) => "Line",
            Self::Star(_) => "Star",
            Self::Ring(_) => "Ring",
            Self::DiamondMesh(_) => "DiamondMesh",
            Self::RandomConnected(_) => "RandomConnected",
        }
    }
}

/// Per-seed `FiberConfig` parameter overrides randomized by `SwarmConfig`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SwarmFiberOverrides {
    pub(crate) tlc_min_value: u128,
    pub(crate) tlc_expiry_delta_ms: u64,
    pub(crate) tlc_fee_proportional_millionths: u128,
}

/// Complete Groce-style swarm configuration derived deterministically from one `seed`.
#[derive(Clone, Debug)]
pub(crate) struct SwarmConfig {
    pub(crate) seed: u64,
    pub(crate) topology_family: TopologyFamily,
    pub(crate) store_channel_cache_capacity: usize,
    pub(crate) fiber_overrides: SwarmFiberOverrides,
    pub(crate) funding_timeout_seconds: u64,
    pub(crate) wan_min_latency_ms: u64,
    pub(crate) wan_max_latency_ms: u64,
    pub(crate) base_drop_rate_ppm: u64,
    pub(crate) lsp_max_active_tenants: usize,
    pub(crate) lsp_token_ttl_secs: u64,
    pub(crate) lsp_max_watch_channels_per_tenant: usize,
    /// Groce `enum_weights` over the 8 `FaultCategory` variants (weight=0 disables that category
    /// for this seed to unmask deeper interactions among remaining categories).
    pub(crate) fault_category_weights: [u64; 8],
    /// Groce `enum_weights` over 5 payment workload kinds:
    /// `[Direct, Multihop, Mpp, Hold, Keysend/Amountless]`.
    pub(crate) payment_kind_weights: [u64; 5],
    /// Continuous clock model per node (`Linear`, `Periodic`, `Step`, `Noisy`).
    pub(crate) node_clocks: Vec<NodeSimClock>,
    /// True when running corpus/regression coverage assertions that require all fault categories.
    pub(crate) full_coverage_mode: bool,
    /// Tail-probe execution budget (`Full` vs `Fast { sample_count }`).
    pub(crate) probe_budget: ProbeBudget,
}

impl SwarmConfig {
    /// Derive a full `SwarmConfig` deterministically from `seed` with zero floating-point math.
    pub(crate) fn from_seed(seed: u64, anchor_ms: u64, full_coverage_mode: bool) -> Self {
        let root = SimPrng::from_seed(seed);
        let mut topo_rng = root.fork("swarm_topology_family");
        let max_nodes = NAMES.len(); // 10
        let topology_family = if full_coverage_mode {
            // Regression/corpus mode preserves the rich diamond mesh so all full-coverage probes
            // remain reachable.
            TopologyFamily::DiamondMesh(topo_rng.range_usize(6, max_nodes.min(8)))
        } else {
            // Balanced multi-family distribution: 40% DiamondMesh (6..=10), 15% Line (2..=6),
            // 15% Star (4..=8), 15% Ring (4..=8), 15% RandomConnected (3..=10).
            match topo_rng.below_u64(20) {
                0..=7 => TopologyFamily::DiamondMesh(topo_rng.range_usize(6, max_nodes)),
                8..=10 => TopologyFamily::Line(topo_rng.range_usize(2, 6)),
                11..=13 => TopologyFamily::Star(topo_rng.range_usize(4, 8)),
                14..=16 => TopologyFamily::Ring(topo_rng.range_usize(4, 8)),
                _ => TopologyFamily::RandomConnected(topo_rng.range_usize(3, max_nodes)),
            }
        };

        let mut cfg_rng = root.fork("swarm_fiber_lsp_config");
        let cache_choices = [0usize, 16, 4096];
        let store_channel_cache_capacity = cache_choices[cfg_rng.index(cache_choices.len())];

        let tlc_min_choices = [0u128, 500, 1_000, 2_000];
        let tlc_min_value = tlc_min_choices[cfg_rng.index(tlc_min_choices.len())];

        let default_delta = fnn::fiber::config::DEFAULT_TLC_EXPIRY_DELTA;
        // `graph.rs` rejects channel updates with `tlc_expiry_delta > DEFAULT_TLC_EXPIRY_DELTA`,
        // so sample strictly <= `DEFAULT_TLC_EXPIRY_DELTA`.
        let delta_offsets: [i64; 3] = [-120_000, -60_000, 0];
        let tlc_expiry_delta_ms = default_delta
            .saturating_add_signed(delta_offsets[cfg_rng.index(delta_offsets.len())])
            .max(60_000);

        // Keep per-hop fee choices in `250..=1_500 ppm` so:
        // (1) 2-3 hop and LSP trampoline routes remain routable under `DEFAULT_MAX_FEE_RATE = 5/1000`,
        // (2) acceptor-side default relay fees stay non-zero so `max_fee_amount: Some(0)` probes
        //     (hot-edge 125-TLC saturation, Bug #29) stay strictly single-hop without relay detours.
        let fee_choices = [250u128, 500, 1_000, 1_500];
        let tlc_fee_proportional_millionths = fee_choices[cfg_rng.index(fee_choices.len())];

        let funding_choices = [8u64, 10, 15, 20];
        let funding_timeout_seconds = funding_choices[cfg_rng.index(funding_choices.len())];

        // WAN latency physics: min in [1, 25] ms, max in [min, 250] ms (kept bounded so Turmoil
        // tick stepping stays crisp even on 10-node topologies).
        let mut wan_rng = root.fork("swarm_wan_physics");
        let wan_min_latency_ms = wan_rng.range_u64(1, 25);
        let wan_max_latency_ms = if wan_rng.chance(Ratio::new(1, 3)) {
            // High-latency WAN tail (up to 250ms) on 1/3 of seeds.
            wan_rng.range_u64(wan_min_latency_ms.max(20), 250)
        } else {
            wan_rng.range_u64(wan_min_latency_ms, 60.max(wan_min_latency_ms))
        };
        let drop_choices = [0u64, 0, 500, 2_000];
        let base_drop_rate_ppm = drop_choices[wan_rng.index(drop_choices.len())];

        // 2 or 3 active tenant slots paired with `max_active_tenants + 1` wallets (3 or 4, fitting
        // `WALLET_HOSTS.len() == 4`) so capacity-bound LRU eviction & lease probes always saturate.
        let lsp_active_choices = [2usize, 3];
        let lsp_max_active_tenants = lsp_active_choices[cfg_rng.index(lsp_active_choices.len())];
        let lsp_ttl_choices = [180u64, 300, 600];
        let lsp_token_ttl_secs = lsp_ttl_choices[cfg_rng.index(lsp_ttl_choices.len())];
        let lsp_watch_choices = [4usize, 8, 16];
        let lsp_max_watch_channels_per_tenant =
            lsp_watch_choices[cfg_rng.index(lsp_watch_choices.len())];

        // Groce swarm feature/fault subset weights.
        let mut groce_rng = root.fork("swarm_groce_weights");
        let fault_category_weights = if full_coverage_mode {
            [4u64; 8]
        } else {
            // Keep >= 5 distinct fault categories active among the 7 deck categories (0..7)
            // so overlap/diversity invariants remain rich while zeroing out 0..3 categories to
            // unmask subtle interactions. On 2-node Line topologies (where Crash cannot fire),
            // guarantee >= 4 non-Crash deck categories stay active.
            let mut w = groce_rng.enum_weights::<8>(5);
            let min_deck = if topology_family.node_count() <= 2 {
                4
            } else {
                5
            };
            let start_idx = if topology_family.node_count() <= 2 {
                1
            } else {
                0
            };
            let mut active_deck: usize = w[start_idx..7].iter().filter(|&&v| v > 0).count();
            while active_deck < min_deck {
                let idx = groce_rng.range_usize(start_idx, 6);
                if w[idx] == 0 {
                    w[idx] = groce_rng.range_u64(1, 16);
                    active_deck += 1;
                }
            }
            w
        };
        let payment_kind_weights = if full_coverage_mode {
            [4u64; 5]
        } else {
            let mut w = groce_rng.enum_weights::<5>(2);
            // Always keep Direct enabled as a safe fallback for 2-node Line topologies.
            if w[0] == 0 {
                w[0] = groce_rng.range_u64(1, 8);
            }
            w
        };

        // Per-node continuous `NodeSimClock` profiles.
        let mut clk_rng = root.fork("swarm_node_clocks");
        let n = topology_family.node_count();
        let mut node_clocks = Vec::with_capacity(n);
        for idx in 0..n {
            if clk_rng.chance(Ratio::new(2, 3)) {
                node_clocks.push(NodeSimClock::sample_for_node(&mut clk_rng, anchor_ms, idx));
            } else {
                node_clocks.push(NodeSimClock::Offset(0));
            }
        }

        Self {
            seed,
            topology_family,
            store_channel_cache_capacity,
            fiber_overrides: SwarmFiberOverrides {
                tlc_min_value,
                tlc_expiry_delta_ms,
                tlc_fee_proportional_millionths,
            },
            funding_timeout_seconds,
            wan_min_latency_ms,
            wan_max_latency_ms,
            base_drop_rate_ppm,
            lsp_max_active_tenants,
            lsp_token_ttl_secs,
            lsp_max_watch_channels_per_tenant,
            fault_category_weights,
            payment_kind_weights,
            node_clocks,
            full_coverage_mode,
            probe_budget: current_probe_budget(),
        }
    }

    /// Deterministically sample a heterogeneous per-edge `commitment_delay_epoch` that is
    /// guaranteed to satisfy `check_tlc_delta_with_epochs` (`2/3 * delay_epoch <= tlc_expiry_delta_ms`)
    /// in BOTH debug builds (`MILLI_SECONDS_PER_EPOCH = 2s`) and release builds (`4h`).
    pub(crate) fn channel_commitment_delay_epoch(
        &self,
        edge_idx: usize,
    ) -> Option<ckb_types::core::EpochNumberWithFraction> {
        use ckb_types::core::EpochNumberWithFraction;

        let max_delta_ms = self.fiber_overrides.tlc_expiry_delta_ms;
        let debug_probe = EpochNumberWithFraction::new(8, 0, 1);
        let candidates: [Option<EpochNumberWithFraction>; 5] =
            if fnn::simulation::tlc_expiry_delay(&debug_probe) <= max_delta_ms {
                [
                    None,
                    Some(EpochNumberWithFraction::new(2, 0, 1)),
                    Some(EpochNumberWithFraction::new(4, 0, 1)),
                    Some(EpochNumberWithFraction::new(6, 0, 1)),
                    Some(EpochNumberWithFraction::new(8, 0, 1)),
                ]
            } else {
                // Release-build epoch duration (4h): sample valid fractional epochs in [1.0, 1.4]
                // where `2/3 * epoch <= 14_280_000ms` (max_delta_ms).
                [
                    None,
                    Some(EpochNumberWithFraction::new(1, 1, 8)),
                    Some(EpochNumberWithFraction::new(1, 1, 4)),
                    Some(EpochNumberWithFraction::new(1, 3, 8)),
                    Some(EpochNumberWithFraction::new(1, 2, 5)),
                ]
            };
        let mut rng = SimPrng::from_seed(self.seed)
            .fork("swarm_edge_commitment_delay")
            .fork(&format!("edge_{edge_idx}"));
        candidates[rng.index(candidates.len())]
            .filter(|e| fnn::simulation::tlc_expiry_delay(e) <= max_delta_ms)
    }

    pub(crate) fn active_fault_categories_count(&self) -> usize {
        self.fault_category_weights
            .iter()
            .filter(|&&w| w > 0)
            .count()
    }
}

impl fmt::Display for SwarmConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "SwarmConfig(seed={} topo={:?} cache={} tlc_min={} tlc_delta={}ms fee_ppm={} fund_to={}s wan={}..{}ms drop_ppm={} lsp_tenants={} lsp_ttl={}s fault_cats={}/8 full_cov={} probe_budget={})",
            self.seed,
            self.topology_family,
            self.store_channel_cache_capacity,
            self.fiber_overrides.tlc_min_value,
            self.fiber_overrides.tlc_expiry_delta_ms,
            self.fiber_overrides.tlc_fee_proportional_millionths,
            self.funding_timeout_seconds,
            self.wan_min_latency_ms,
            self.wan_max_latency_ms,
            self.base_drop_rate_ppm,
            self.lsp_max_active_tenants,
            self.lsp_token_ttl_secs,
            self.active_fault_categories_count(),
            self.full_coverage_mode,
            self.probe_budget.cli_value()
        )
    }
}
