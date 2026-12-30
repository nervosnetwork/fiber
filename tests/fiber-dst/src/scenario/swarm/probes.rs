//! Declarative tail-probe scheduling (`ProbeBudgetScheduler`) for continuous Swarm runs.
//!
//! Replaces the ad-hoc serial invocation of 35 specialized tail probes at the end of
//! `Driver::random` with a single deep module that owns:
//! - the canonical tail-probe registry (`TailProbeId::ALL`), ordered so non-destructive
//!   live-mesh probes always precede destructive close/reorg probes,
//! - topology eligibility filtering (`requires_diamond_core`),
//! - seed-isolated deterministic sampling for `ProbeBudget::Fast` via `SimPrng::fork`
//!   (leaving Phase 1–3 chaos RNG streams completely untouched), and
//! - coverage-key attribution so `sweep --assert-coverage` in `Fast` mode accurately
//!   distinguishes unscheduled tail probes from genuine zero-hit regressions.

use std::collections::BTreeSet;

use anyhow::{Context, Result};
use fnn::fiber::Hash256;

use crate::prng::SimPrng;

use super::config::ProbeBudget;
use super::random::Topology;
use super::{Driver, Edge, FUNDING_AMOUNT};

#[cfg(test)]
mod tests;

/// Coverage key prefix recorded whenever a tail probe is scheduled on a seed.
pub const TAIL_PROBE_SCHEDULED_PREFIX: &str = "tail_probe_scheduled:";

/// Stable identifier for every specialized tail probe registered in `ProbeBudgetScheduler`.
///
/// Variant declaration order is the canonical execution order: non-destructive live-mesh probes
/// precede destructive close/reorg/breach probes so both `Full` and `Fast` schedules observe
/// intact mesh liquidity when non-destructive probes are selected.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TailProbeId {
    M3VariantDiversification,
    Bug20PreimageOracle,
    ManualHoldAndRelayCollision,
    AbandonChannelRestart,
    WaveOpeningCut,
    CoopCloseReorg,
    ActiveTlcForceCloseReorg,
    DeepTwoBlockReorgSettlement,
    TrampolineForceCloseReorg,
    TrampolineMppForceCloseReorg,
    DoubleAdjacentForceClose,
    WatchtowerEarlySweepAndCombinedTerminal,
    StaggeredMppDeadline,
    PeerShutdownDuringHoldTlc,
    CrossAssetTlc,
    ChannelFeeAndOnionAdversarial,
    MidhopDynamicChannelUpdate,
    AdversarialGossipChaos,
    Bug28AndBug29Mpp,
    Bugs40_44_50,
    NetworkTypesChaos,
    CchChaos,
    GossipStaleSpentChaos,
    StaleChannelHoldRecovery,
    RevokedCommitmentBreach,
    PendingOfferEviction,
    RevokedBreachReorg,
    CchForceCloseReorg,
    CchSendBtcForceCloseReorg,
    FundingReorg,
    ExternalFundingInputSpent,
    MutualShutdownRace,
    SupersededMultiTlc,
    StorageCorruptionFailClosed,
    PartialCoreLiveness,
}

impl TailProbeId {
    /// Complete canonical tail-probe registry in deterministic execution order.
    pub const ALL: &'static [Self] = &[
        Self::M3VariantDiversification,
        Self::Bug20PreimageOracle,
        Self::ManualHoldAndRelayCollision,
        Self::AbandonChannelRestart,
        Self::WaveOpeningCut,
        Self::CoopCloseReorg,
        Self::ActiveTlcForceCloseReorg,
        Self::DeepTwoBlockReorgSettlement,
        Self::TrampolineForceCloseReorg,
        Self::TrampolineMppForceCloseReorg,
        Self::DoubleAdjacentForceClose,
        Self::WatchtowerEarlySweepAndCombinedTerminal,
        Self::StaggeredMppDeadline,
        Self::PeerShutdownDuringHoldTlc,
        Self::CrossAssetTlc,
        Self::ChannelFeeAndOnionAdversarial,
        Self::MidhopDynamicChannelUpdate,
        Self::AdversarialGossipChaos,
        Self::Bug28AndBug29Mpp,
        Self::Bugs40_44_50,
        Self::NetworkTypesChaos,
        Self::CchChaos,
        Self::GossipStaleSpentChaos,
        Self::StaleChannelHoldRecovery,
        Self::RevokedCommitmentBreach,
        Self::PendingOfferEviction,
        Self::RevokedBreachReorg,
        Self::CchForceCloseReorg,
        Self::CchSendBtcForceCloseReorg,
        Self::FundingReorg,
        Self::ExternalFundingInputSpent,
        Self::MutualShutdownRace,
        Self::SupersededMultiTlc,
        Self::StorageCorruptionFailClosed,
        Self::PartialCoreLiveness,
    ];

    /// Stable snake_case identifier used in traces and `tail_probe_scheduled:<name>` coverage keys.
    pub const fn name(self) -> &'static str {
        match self {
            Self::M3VariantDiversification => "m3_variant_diversification",
            Self::Bug20PreimageOracle => "bug20_preimage_oracle",
            Self::ManualHoldAndRelayCollision => "manual_hold_and_relay_collision",
            Self::AbandonChannelRestart => "abandon_channel_restart",
            Self::WaveOpeningCut => "wave_opening_cut",
            Self::CoopCloseReorg => "coop_close_reorg",
            Self::ActiveTlcForceCloseReorg => "active_tlc_force_close_reorg",
            Self::DeepTwoBlockReorgSettlement => "deep_two_block_reorg_settlement",
            Self::TrampolineForceCloseReorg => "trampoline_force_close_reorg",
            Self::TrampolineMppForceCloseReorg => "trampoline_mpp_force_close_reorg",
            Self::DoubleAdjacentForceClose => "double_adjacent_force_close",
            Self::WatchtowerEarlySweepAndCombinedTerminal => {
                "watchtower_early_sweep_and_combined_terminal"
            }
            Self::StaggeredMppDeadline => "staggered_mpp_deadline",
            Self::PeerShutdownDuringHoldTlc => "peer_shutdown_during_hold_tlc",
            Self::CrossAssetTlc => "cross_asset_tlc",
            Self::ChannelFeeAndOnionAdversarial => "channel_fee_and_onion_adversarial",
            Self::MidhopDynamicChannelUpdate => "midhop_dynamic_channel_update",
            Self::AdversarialGossipChaos => "adversarial_gossip_chaos",
            Self::Bug28AndBug29Mpp => "bug28_and_bug29_mpp",
            Self::Bugs40_44_50 => "bugs40_44_50",
            Self::NetworkTypesChaos => "network_types_chaos",
            Self::CchChaos => "cch_chaos",
            Self::GossipStaleSpentChaos => "gossip_stale_spent_chaos",
            Self::StaleChannelHoldRecovery => "stale_channel_hold_recovery",
            Self::RevokedCommitmentBreach => "revoked_commitment_breach",
            Self::PendingOfferEviction => "pending_offer_eviction",
            Self::RevokedBreachReorg => "revoked_breach_reorg",
            Self::CchForceCloseReorg => "cch_force_close_reorg",
            Self::CchSendBtcForceCloseReorg => "cch_send_btc_force_close_reorg",
            Self::FundingReorg => "funding_reorg",
            Self::ExternalFundingInputSpent => "external_funding_input_spent",
            Self::MutualShutdownRace => "mutual_shutdown_race",
            Self::SupersededMultiTlc => "superseded_multi_tlc",
            Self::StorageCorruptionFailClosed => "storage_corruption_fail_closed",
            Self::PartialCoreLiveness => "partial_core_liveness",
        }
    }

    /// Whether this probe requires a 4-node diamond core (`topology.has_diamond_core()`).
    pub const fn requires_diamond_core(self) -> bool {
        matches!(
            self,
            Self::M3VariantDiversification
                | Self::DoubleAdjacentForceClose
                | Self::StaggeredMppDeadline
                | Self::PeerShutdownDuringHoldTlc
                | Self::CrossAssetTlc
                | Self::ChannelFeeAndOnionAdversarial
                | Self::MidhopDynamicChannelUpdate
                | Self::AdversarialGossipChaos
                | Self::Bug28AndBug29Mpp
                | Self::Bugs40_44_50
        )
    }

    /// `SWARM_COVERAGE_PROBES` keys produced exclusively by this tail probe.
    pub const fn coverage_keys(self) -> &'static [&'static str] {
        match self {
            Self::M3VariantDiversification => &["swarm_variant_trampoline_2hop"],
            Self::Bug20PreimageOracle => &["swarm_bug20_invoiceless_preimage_oracle_blocked"],
            Self::ManualHoldAndRelayCollision => &[
                "chaos_same_hash_relay_restart",
                "chaos_queued_forward_same_hash_restart",
            ],
            Self::CoopCloseReorg => &["chaos_coop_close_reorg"],
            Self::TrampolineForceCloseReorg => &["chaos_trampoline_force_close_reorg"],
            Self::DoubleAdjacentForceClose => &["swarm_dynamic_min_fee_rate_1104"],
            Self::StaggeredMppDeadline => &["chaos_staggered_mpp_deadline_restart"],
            Self::PeerShutdownDuringHoldTlc => &["peer_shutdown_during_hold_tlc"],
            Self::MidhopDynamicChannelUpdate => &["swarm_midhop_dynamic_channel_update_reroute"],
            Self::AdversarialGossipChaos => &["gossip_filter_unsubscribe_resubscribe"],
            Self::Bug28AndBug29Mpp => &[
                "swarm_bug28_mpp_partial_settle_safe",
                "swarm_bug29_nonhold_mpp_restart_timeout",
            ],
            Self::Bugs40_44_50 => &[
                "swarm_bug40_build_router_expiry_and_policy",
                "swarm_bug44_early_opening_is_risk_of_penalty",
                "swarm_bug50_self_payment_max_fee_enforced",
            ],
            Self::CchChaos => &[
                "cch_lnd_delayed_reordered_stream_events",
                "chaos_cch_source_and_tracker_eviction",
                "cch_restart_accepted_under_pressure",
                "cch_lnd_forged_preimage_rejected",
            ],
            Self::GossipStaleSpentChaos => &[
                "gossip_stale_spent_trailing_channel_update",
                "gossip_stale_spent_announcement_no_ban",
            ],
            Self::StaleChannelHoldRecovery => &["stale_backup_remote_force_close_reconciles"],
            Self::RevokedCommitmentBreach => &["swarm_revoked_commitment_penalty_swept"],
            Self::CchSendBtcForceCloseReorg => &[
                "cch_send_btc_open_invoice_protected",
                "cch_send_btc_duplicate_rpc_preserves_invoice_event",
            ],
            Self::MutualShutdownRace => &["chaos_mutual_shutdown_tlc_race"],
            Self::StorageCorruptionFailClosed => &["swarm_storage_corruption_fail_closed"],
            Self::PartialCoreLiveness => &["swarm_partial_core_liveness_verified"],
            Self::AbandonChannelRestart
            | Self::WaveOpeningCut
            | Self::ActiveTlcForceCloseReorg
            | Self::DeepTwoBlockReorgSettlement
            | Self::TrampolineMppForceCloseReorg
            | Self::WatchtowerEarlySweepAndCombinedTerminal
            | Self::CrossAssetTlc
            | Self::ChannelFeeAndOnionAdversarial
            | Self::NetworkTypesChaos
            | Self::PendingOfferEviction
            | Self::RevokedBreachReorg
            | Self::CchForceCloseReorg
            | Self::FundingReorg
            | Self::ExternalFundingInputSpent
            | Self::SupersededMultiTlc => &[],
        }
    }
}

/// Shared execution context passed to tail probes invoked by [`ProbeBudgetScheduler`].
pub(super) struct TailProbeContext<'a> {
    seed: u64,
    topology: &'a Topology,
    edges: &'a [Edge],
    links: &'a [(usize, usize)],
    lsp: bool,
    excluded: Vec<Hash256>,
    post_rng: SimPrng,
    ch_hold_rng: SimPrng,
}

impl<'a> TailProbeContext<'a> {
    pub(super) fn new(
        seed: u64,
        topology: &'a Topology,
        edges: &'a [Edge],
        links: &'a [(usize, usize)],
        lsp: bool,
        initial_excluded_channel: Hash256,
    ) -> Self {
        Self {
            seed,
            topology,
            edges,
            links,
            lsp,
            excluded: vec![initial_excluded_channel],
            post_rng: SimPrng::from_seed(seed).fork("post_wave_probes"),
            ch_hold_rng: SimPrng::from_seed(seed).fork("ch_hold_probes"),
        }
    }
}

/// Deterministic scheduler that selects and executes continuous-mode Swarm tail probes
/// according to [`ProbeBudget`].
#[derive(Clone, Debug)]
pub struct ProbeBudgetScheduler {
    seed: u64,
    budget: ProbeBudget,
    selected: Vec<TailProbeId>,
}

impl ProbeBudgetScheduler {
    /// Build a deterministic tail-probe schedule for `(seed, budget, has_diamond_core)`.
    ///
    /// Uses a dedicated `SimPrng::from_seed(seed).fork("probe_budget_scheduler")` stream so
    /// selecting probes never perturbs any Phase 1–3 chaos RNG stream. Selected probes are
    /// always returned in canonical registry order (`TailProbeId::ALL`).
    pub fn new(seed: u64, budget: ProbeBudget, has_diamond_core: bool) -> Result<Self> {
        budget.validate()?;
        let eligible: Vec<TailProbeId> = TailProbeId::ALL
            .iter()
            .copied()
            .filter(|probe| !probe.requires_diamond_core() || has_diamond_core)
            .collect();
        let selected = match budget {
            ProbeBudget::Full => eligible,
            ProbeBudget::Fast { sample_count } => {
                let mut pool = eligible;
                let mut rng = SimPrng::from_seed(seed).fork("probe_budget_scheduler");
                rng.shuffle(&mut pool);
                pool.truncate(sample_count.min(pool.len()));
                // Restore canonical registry order so non-destructive probes always run before
                // destructive close/reorg probes.
                pool.sort_unstable();
                pool
            }
        };
        Ok(Self {
            seed,
            budget,
            selected,
        })
    }

    /// Return the selected tail probes in canonical execution order.
    pub fn selected(&self) -> &[TailProbeId] {
        &self.selected
    }

    /// Return the active [`ProbeBudget`].
    pub fn budget(&self) -> ProbeBudget {
        self.budget
    }

    /// Given the set of scheduled probe names observed across one or more runs (extracted from
    /// `tail_probe_scheduled:<name>` coverage keys), return the `SWARM_COVERAGE_PROBES` keys
    /// owned by tail probes that were NEVER scheduled.
    pub fn unscheduled_coverage_keys(
        scheduled_probe_names: &BTreeSet<String>,
    ) -> BTreeSet<&'static str> {
        let mut unscheduled = BTreeSet::new();
        for &probe in TailProbeId::ALL {
            if !scheduled_probe_names.contains(probe.name()) {
                for &key in probe.coverage_keys() {
                    unscheduled.insert(key);
                }
            }
        }
        unscheduled
    }

    /// Execute all selected tail probes against `driver` in canonical order, recording
    /// `tail_probe_scheduled:<name>` coverage telemetry for each scheduled probe.
    pub(super) fn run_all(
        &self,
        driver: &mut Driver,
        ctx: &mut TailProbeContext<'_>,
    ) -> Result<()> {
        let names: Vec<&'static str> = self.selected.iter().map(|p| p.name()).collect();
        driver.runtime.note(format_args!(
            "probe_budget_scheduler seed={} budget={} selected={}/{} probes={names:?}",
            self.seed,
            self.budget.cli_value(),
            self.selected.len(),
            TailProbeId::ALL.len(),
        ));
        for &probe in &self.selected {
            driver
                .coverage
                .hit(format!("{TAIL_PROBE_SCHEDULED_PREFIX}{}", probe.name()));
            self.run_one(probe, driver, ctx)?;
        }
        Ok(())
    }

    fn run_one(
        &self,
        probe: TailProbeId,
        driver: &mut Driver,
        ctx: &mut TailProbeContext<'_>,
    ) -> Result<()> {
        let seed = ctx.seed;
        match probe {
            TailProbeId::M3VariantDiversification => {
                driver.run_swarm_m3_variant_diversification(
                    ctx.edges,
                    ctx.topology.core,
                    seed,
                    ctx.lsp,
                )?;
            }
            TailProbeId::Bug20PreimageOracle => {
                driver.run_random_bug20_preimage_oracle_probe(seed, ctx.edges)?;
            }
            TailProbeId::ManualHoldAndRelayCollision => {
                driver.run_random_manual_hold_and_relay_collision(
                    ctx.edges,
                    &ctx.excluded,
                    &mut ctx.post_rng,
                )?;
            }
            TailProbeId::AbandonChannelRestart => {
                driver.run_random_abandon_channel_restart(
                    ctx.topology.node_count(),
                    ctx.links,
                    &mut ctx.post_rng,
                )?;
            }
            TailProbeId::WaveOpeningCut => {
                driver.run_wave_opening_cut(seed)?;
            }
            TailProbeId::CoopCloseReorg => {
                if let Some(coop_ch) = driver.run_random_coop_close_reorg(
                    ctx.edges,
                    ctx.links,
                    &ctx.excluded,
                    &mut ctx.post_rng,
                )? {
                    ctx.excluded.push(coop_ch);
                }
            }
            TailProbeId::ActiveTlcForceCloseReorg => {
                if let Some(reorg_ch) = driver.run_random_active_tlc_force_close_reorg(
                    seed,
                    ctx.edges,
                    &ctx.excluded,
                )? {
                    ctx.excluded.push(reorg_ch);
                }
            }
            TailProbeId::DeepTwoBlockReorgSettlement => {
                driver.run_seeded_deep_two_block_reorg_settlement_probe(seed)?;
            }
            TailProbeId::TrampolineForceCloseReorg => {
                if let Some(tramp_ch) =
                    driver.run_seeded_trampoline_force_close_reorg_probe(seed)?
                {
                    ctx.excluded.push(tramp_ch);
                }
            }
            TailProbeId::TrampolineMppForceCloseReorg => {
                if let Some(tramp_mpp_ch) =
                    driver.run_seeded_trampoline_mpp_force_close_reorg_probe(seed)?
                {
                    ctx.excluded.push(tramp_mpp_ch);
                }
            }
            TailProbeId::DoubleAdjacentForceClose => {
                driver.run_random_double_adjacent_force_close(
                    ctx.edges,
                    ctx.topology.core,
                    &ctx.excluded,
                    &mut ctx.post_rng,
                )?;
            }
            TailProbeId::WatchtowerEarlySweepAndCombinedTerminal => {
                driver.run_random_watchtower_early_sweep_and_combined_terminal(
                    ctx.edges,
                    &ctx.excluded,
                    &mut ctx.post_rng,
                )?;
            }
            TailProbeId::StaggeredMppDeadline => {
                driver.run_random_staggered_mpp_deadline_probe(
                    ctx.topology.core,
                    &mut ctx.post_rng,
                )?;
            }
            TailProbeId::PeerShutdownDuringHoldTlc => {
                driver.run_random_peer_shutdown_during_hold_tlc(
                    ctx.topology.core,
                    &mut ctx.ch_hold_rng,
                )?;
            }
            TailProbeId::CrossAssetTlc => {
                driver.run_random_cross_asset_tlc_probe(ctx.topology.core, &mut ctx.ch_hold_rng)?;
            }
            TailProbeId::ChannelFeeAndOnionAdversarial => {
                driver.run_random_channel_fee_and_onion_adversarial_probe(
                    ctx.edges,
                    &ctx.excluded,
                    ctx.topology.core,
                    &mut ctx.ch_hold_rng,
                )?;
            }
            TailProbeId::MidhopDynamicChannelUpdate => {
                driver.run_random_midhop_dynamic_channel_update_probe(
                    ctx.edges,
                    &ctx.excluded,
                    ctx.topology.core,
                    &mut ctx.ch_hold_rng,
                )?;
            }
            TailProbeId::AdversarialGossipChaos => {
                driver.run_random_adversarial_gossip_chaos(seed)?;
            }
            TailProbeId::Bug28AndBug29Mpp => {
                driver.run_random_bug28_and_bug29_mpp_probes(seed, ctx.topology.core)?;
            }
            TailProbeId::Bugs40_44_50 => {
                driver.run_random_bugs40_44_50_probes(ctx.topology.core)?;
            }
            TailProbeId::NetworkTypesChaos => {
                driver.run_random_network_types_chaos(seed, ctx.topology, ctx.edges)?;
            }
            TailProbeId::CchChaos => {
                driver.run_seeded_cch_chaos_probe(seed)?;
            }
            TailProbeId::GossipStaleSpentChaos => {
                driver.run_seeded_gossip_stale_spent_chaos_probe(seed)?;
            }
            TailProbeId::StaleChannelHoldRecovery => {
                driver.run_random_stale_channel_hold_recovery_probe(ctx.edges, seed)?;
            }
            TailProbeId::RevokedCommitmentBreach => {
                let breach_edge;
                let breach_edges = if ctx.edges.iter().any(|edge| {
                    !ctx.excluded.contains(&edge.channel)
                        && driver
                            .runtime
                            .channel_online(edge.sender, edge.receiver, &edge.channel)
                        && [edge.sender, edge.receiver].into_iter().all(|node| {
                            driver
                                .runtime
                                .channel(node, &edge.channel)
                                .is_some_and(|state| {
                                    !state.tlc_state.waiting_ack && !state.any_tlc_pending()
                                })
                        })
                        && [edge.sender, edge.receiver].into_iter().any(|node| {
                            driver
                                .runtime
                                .channel(node, &edge.channel)
                                .is_some_and(|state| state.get_local_balance() >= 100 * 100_000_000)
                        })
                }) {
                    ctx.edges
                } else {
                    // Probes earlier in the run can use up the idle CKB channels. The fixed
                    // fixture's A-B fallback is unavailable on some random topologies.
                    let &(from, to) = ctx
                        .links
                        .iter()
                        .find(|&&(from, to)| driver.runtime.link(from, to))
                        .context("no connected mesh link for the watchtower breach probe")?;
                    breach_edge = driver.public_edge(from, to, FUNDING_AMOUNT, 0)?;
                    std::slice::from_ref(&breach_edge)
                };
                driver
                    .run_seeded_revoked_commitment_breach_probe(seed, breach_edges, &ctx.excluded)
                    .context("random watchtower breach probe")?;
            }
            TailProbeId::PendingOfferEviction => {
                driver.run_random_pending_offer_eviction_probe(ctx.edges, seed)?;
            }
            TailProbeId::RevokedBreachReorg => {
                driver
                    .run_seeded_revoked_breach_reorg_probe(seed)
                    .context("random revoked breach reorg resweep probe")?;
            }
            TailProbeId::CchForceCloseReorg => {
                driver.run_seeded_cch_force_close_reorg_probe(seed)?;
            }
            TailProbeId::CchSendBtcForceCloseReorg => {
                driver.run_seeded_cch_send_btc_force_close_reorg_probe(seed)?;
            }
            TailProbeId::FundingReorg => {
                driver.run_seeded_funding_reorg_probe(seed)?;
            }
            TailProbeId::ExternalFundingInputSpent => {
                driver.run_seeded_external_funding_input_spent_probe(seed)?;
            }
            TailProbeId::MutualShutdownRace => {
                driver.run_seeded_mutual_shutdown_race_probe(seed)?;
            }
            TailProbeId::SupersededMultiTlc => {
                driver.run_seeded_superseded_multi_tlc_probe(seed)?;
            }
            TailProbeId::StorageCorruptionFailClosed => {
                driver.run_storage_corruption_fail_closed_probe(seed)?;
            }
            TailProbeId::PartialCoreLiveness => {
                driver.run_partial_core_liveness_phase(seed, ctx.topology, ctx.edges)?;
            }
        }
        Ok(())
    }
}
