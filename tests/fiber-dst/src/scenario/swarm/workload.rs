//! Tick-driven reactive `WorkloadEngine` with Markov idle/burst regime switching, bimodal
//! hot/cold `(payer, payee)` sampling, Groce `enum_weights` payment-kind selection, live
//! balance/online awareness, and organic mid-wave topology & policy churn (channel open/fee
//! update/tenant toggle).

use crate::prng::{Ratio, SimPrng};

#[cfg(test)]
mod tests;

/// Two-state Markov traffic regime producing realistic quiet lulls and high-contention bursts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TrafficRegime {
    Idle,
    Burst,
}

/// Organic mid-wave topology or policy churn action proposed by `WorkloadEngine`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReactiveChurnAction {
    /// Update channel TLC fee rate (`tlc_fee_proportional_millionths`) on a live ready channel.
    UpdateChannelFee {
        edge_idx: usize,
        new_fee_ppm: u128,
    },
    /// Open an additional live channel on an online pair during active payment traffic.
    OpenHotChannel { from: usize, to: usize },
    /// Temporarily partition/repair or bounce an LSP hosted tenant wallet mid-wave.
    ToggleTenantLink { wallet: usize },
}

/// Standard V2 `CommitmentLock` (58-byte args) occupied capacity threshold (99 CKB in shannons).
pub(crate) const OCCUPIED_CAP_THRESHOLD_SHANNONS: u128 = 9_900_000_000;

/// Multimodal boundary amount regime sampled by `WorkloadEngine`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AmountRegime {
    /// Dust / tiny amounts (`1..=5_000` shannons).
    Dust,
    /// Standard small amounts (`5_000..=500_000` shannons).
    StandardSmall,
    /// Strictly below V2 `CommitmentLock` occupied capacity (`10..=98 CKB`).
    SubOccupiedCap,
    /// Exactly at V2 `CommitmentLock` occupied capacity (`99 CKB`).
    AtOccupiedCap,
    /// Above V2 `CommitmentLock` occupied capacity (`100..=250 CKB`).
    AboveOccupiedCap,
}

/// Sample a deterministic multimodal boundary amount bounded by available liquidity `max_liq`.
pub(crate) fn sample_boundary_amount(rng: &mut SimPrng, max_liq: u128) -> (u128, AmountRegime) {
    let pick = rng.below_u64(20);
    // Only select large CKB-scale boundary regimes when liquidity comfortably supports them.
    match pick {
        0..=2 => {
            let hi = max_liq.clamp(1, 5_000) as u64;
            (u128::from(rng.range_u64(1, hi)), AmountRegime::Dust)
        }
        3..=5 if max_liq >= 20_000_000_000 => {
            let hi = (max_liq / 4)
                .clamp(1_000_000_000, OCCUPIED_CAP_THRESHOLD_SHANNONS - 100_000_000)
                as u64;
            (
                u128::from(rng.range_u64(1_000_000_000, hi)),
                AmountRegime::SubOccupiedCap,
            )
        }
        6..=8 if max_liq >= 20_000_000_000 => {
            (OCCUPIED_CAP_THRESHOLD_SHANNONS, AmountRegime::AtOccupiedCap)
        }
        9..=11 if max_liq >= 30_000_000_000 => {
            let lo = OCCUPIED_CAP_THRESHOLD_SHANNONS + 100_000_000;
            let hi = (max_liq / 3).min(25_000_000_000).max(lo) as u64;
            (
                u128::from(rng.range_u64(lo as u64, hi)),
                AmountRegime::AboveOccupiedCap,
            )
        }
        _ => {
            let cap_hi = (max_liq / 20).clamp(5_000, 500_000) as u64;
            (
                u128::from(rng.range_u64(5_000, cap_hi)),
                AmountRegime::StandardSmall,
            )
        }
    }
}

/// Payment proposal emitted reactively by `WorkloadEngine` based on live node availability.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ReactiveOrderSpec {
    pub(crate) from: usize,
    pub(crate) to: usize,
    /// Kind index in `0..5`: `0=Direct, 1=Multihop, 2=Mpp, 3=Hold, 4=Amountless/Keysend`.
    pub(crate) kind_idx: usize,
    pub(crate) amount: u128,
    pub(crate) amount_regime: AmountRegime,
}

/// Open-ended tick-driven workload generator replacing rigid pre-baked static schedules.
pub(crate) struct WorkloadEngine {
    rng: SimPrng,
    regime: TrafficRegime,
    hot_pairs: Vec<(usize, usize)>,
    cold_pairs: Vec<(usize, usize)>,
    payment_kind_weights: [u64; 5],
    remaining_budget: usize,
    emitted_payments: usize,
    regime_transitions: u64,
    churn_actions_emitted: u64,
    burst_batch_size: usize,
    last_churn_tick: usize,
}

impl WorkloadEngine {
    /// Construct a reactive engine from `(seed, all_pairs, payment_kind_weights, budget, burst_batch)`.
    pub(crate) fn new(
        seed: u64,
        mut all_pairs: Vec<(usize, usize)>,
        payment_kind_weights: [u64; 5],
        budget: usize,
        burst_batch_size: usize,
    ) -> Self {
        let mut rng = SimPrng::from_seed(seed).fork("reactive_workload_engine");
        rng.shuffle(&mut all_pairs);
        // 80/20 hot/cold split: top 25% of pairs (min 1, max 6) form the hot contention cluster.
        let hot_count = (all_pairs.len() / 4).clamp(1, 6).min(all_pairs.len());
        let cold_pairs = all_pairs.split_off(hot_count);
        let hot_pairs = all_pairs;
        let regime = if rng.bool() {
            TrafficRegime::Burst
        } else {
            TrafficRegime::Idle
        };
        Self {
            rng,
            regime,
            hot_pairs,
            cold_pairs,
            payment_kind_weights,
            remaining_budget: budget,
            emitted_payments: 0,
            regime_transitions: 0,
            churn_actions_emitted: 0,
            burst_batch_size: burst_batch_size.max(1),
            last_churn_tick: 0,
        }
    }

    #[cfg(test)]
    pub(crate) fn regime(&self) -> TrafficRegime {
        self.regime
    }

    pub(crate) fn emitted_payments(&self) -> usize {
        self.emitted_payments
    }

    pub(crate) fn regime_transitions(&self) -> u64 {
        self.regime_transitions
    }

    #[cfg(test)]
    pub(crate) fn churn_actions_emitted(&self) -> u64 {
        self.churn_actions_emitted
    }

    pub(crate) fn is_exhausted(&self) -> bool {
        self.remaining_budget == 0
    }

    /// Advance the 2-state Markov traffic regime (`Idle <-> Burst`) by one tick.
    pub(crate) fn step_regime(&mut self) -> TrafficRegime {
        let next = match self.regime {
            // Idle stays idle ~70% of ticks, flips to Burst ~30% of ticks.
            TrafficRegime::Idle => {
                if self.rng.chance(Ratio::new(3, 10)) {
                    TrafficRegime::Burst
                } else {
                    TrafficRegime::Idle
                }
            }
            // Burst stays bursting ~80% of ticks, cools to Idle ~20% of ticks.
            TrafficRegime::Burst => {
                if self.rng.chance(Ratio::new(1, 5)) {
                    TrafficRegime::Idle
                } else {
                    TrafficRegime::Burst
                }
            }
        };
        if next != self.regime {
            self.regime = next;
            self.regime_transitions = self.regime_transitions.saturating_add(1);
        }
        self.regime
    }

    /// Sample a batch of reactive payment specs for this tick, filtering strictly to currently
    /// online `(from, to)` pairs with positive available outbound liquidity.
    pub(crate) fn next_tick_orders(
        &mut self,
        is_pair_ready: impl Fn(usize, usize) -> Option<u128>,
    ) -> Vec<ReactiveOrderSpec> {
        if self.remaining_budget == 0 || self.hot_pairs.is_empty() {
            return Vec::new();
        }
        self.step_regime();
        let target_count = match self.regime {
            TrafficRegime::Idle => {
                if self.rng.chance(Ratio::new(1, 3)) {
                    1
                } else {
                    0
                }
            }
            TrafficRegime::Burst => self.rng.range_usize(1, self.burst_batch_size),
        }
        .min(self.remaining_budget);

        let mut out = Vec::with_capacity(target_count);
        for _ in 0..target_count {
            let mut chosen = None;
            // Try up to 8 hot/cold picks to find an online, liquid pair.
            for _ in 0..8 {
                let pair = if self.cold_pairs.is_empty() || self.rng.chance(Ratio::new(4, 5)) {
                    self.hot_pairs[self.rng.index(self.hot_pairs.len())]
                } else {
                    self.cold_pairs[self.rng.index(self.cold_pairs.len())]
                };
                if let Some(max_liq) = is_pair_ready(pair.0, pair.1) {
                    if max_liq >= 5_000 {
                        chosen = Some((pair.0, pair.1, max_liq));
                        break;
                    }
                }
            }
            let Some((from, to, max_liq)) = chosen else {
                continue;
            };
            let kind_idx = self.rng.choose_weighted(&self.payment_kind_weights);
            let (amount, amount_regime) = sample_boundary_amount(&mut self.rng, max_liq);
            self.remaining_budget -= 1;
            self.emitted_payments += 1;
            out.push(ReactiveOrderSpec {
                from,
                to,
                kind_idx,
                amount,
                amount_regime,
            });
        }
        out
    }

    /// Optionally propose one organic mid-wave topology/policy churn action (fee rate update,
    /// new hot-link channel open, or LSP tenant toggle) bounded to avoid flooding the wave.
    pub(crate) fn maybe_propose_churn(
        &mut self,
        tick: usize,
        edge_count: usize,
        wallet_count: usize,
        max_churn: u64,
    ) -> Option<ReactiveChurnAction> {
        if self.churn_actions_emitted >= max_churn || tick < self.last_churn_tick + 20 {
            return None;
        }
        if !self.rng.chance(Ratio::new(1, 6)) {
            return None;
        }
        self.last_churn_tick = tick;
        let pick = self.rng.below_u64(3);
        let action = match pick {
            0 if edge_count > 0 => {
                let edge_idx = self.rng.index(edge_count);
                // Toggle strictly between `RELAY_FEE_PPM` and `MUTATED_RELAY_FEE_PPM` so
                // `Ledger::check_attempt` audits every mid-wave fee transition with zero drift.
                let new_fee_ppm = if self.rng.bool() {
                    super::MUTATED_RELAY_FEE_PPM
                } else {
                    super::RELAY_FEE_PPM
                };
                ReactiveChurnAction::UpdateChannelFee {
                    edge_idx,
                    new_fee_ppm,
                }
            }
            1 if !self.hot_pairs.is_empty() => {
                let (from, to) = self.hot_pairs[self.rng.index(self.hot_pairs.len())];
                ReactiveChurnAction::OpenHotChannel { from, to }
            }
            _ if wallet_count > 0 => ReactiveChurnAction::ToggleTenantLink {
                wallet: self.rng.index(wallet_count),
            },
            _ if edge_count > 0 => ReactiveChurnAction::UpdateChannelFee {
                edge_idx: self.rng.index(edge_count),
                new_fee_ppm: super::MUTATED_RELAY_FEE_PPM,
            },
            _ => return None,
        };
        self.churn_actions_emitted = self.churn_actions_emitted.saturating_add(1);
        Some(action)
    }
}
