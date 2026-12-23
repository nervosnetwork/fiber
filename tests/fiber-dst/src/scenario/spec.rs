//! Declarative scenario registry unifying CLI fixtures, corpus parsing, and replay tests.

use super::{HardeningProbe, Scenario};

/// Declarative specification binding a canonical CLI/corpus fixture name to its [`Scenario`].
#[derive(Clone, Copy, Debug)]
pub struct ScenarioSpec {
    pub name: &'static str,
    pub scenario: Scenario,
}

/// Canonical table of all named fixture scenarios supported by `fiber-dst`.
pub const SCENARIO_SPECS: &[ScenarioSpec] = &[
    ScenarioSpec {
        name: "watchtower-settlement",
        scenario: Scenario::WatchtowerSettlement,
    },
    ScenarioSpec {
        name: "watchtower-superseded",
        scenario: Scenario::WatchtowerSuperseded,
    },
    ScenarioSpec {
        name: "crash-before-ack",
        scenario: Scenario::CrashBeforeAck,
    },
    ScenarioSpec {
        name: "two-node-faults",
        scenario: Scenario::TwoNodeFaults,
    },
    ScenarioSpec {
        name: "swarm",
        scenario: Scenario::Swarm,
    },
    ScenarioSpec {
        name: "faults",
        scenario: Scenario::Faults,
    },
    ScenarioSpec {
        name: "multihop",
        scenario: Scenario::Multihop,
    },
    ScenarioSpec {
        name: "mpp",
        scenario: Scenario::Mpp,
    },
    ScenarioSpec {
        name: "funding-abort-recovery",
        scenario: Scenario::FundingAbortRecovery,
    },
    ScenarioSpec {
        name: "funding-signature-replay",
        scenario: Scenario::FundingSignatureReplay,
    },
    ScenarioSpec {
        name: "parallel-funding",
        scenario: Scenario::ParallelFunding { mixed: false },
    },
    ScenarioSpec {
        name: "channel-id-rewrite-sync",
        scenario: Scenario::ChannelIdRewrite {
            after_commit: false,
        },
    },
    ScenarioSpec {
        name: "channel-id-rewrite-crash",
        scenario: Scenario::ChannelIdRewrite { after_commit: true },
    },
    ScenarioSpec {
        name: "parallel-funding-cleanup",
        scenario: Scenario::ParallelFundingCleanup,
    },
    ScenarioSpec {
        name: "parallel-funding-abort",
        scenario: Scenario::ParallelFunding { mixed: true },
    },
    ScenarioSpec {
        name: "lsp-offline-delivery",
        scenario: Scenario::LspOfflineDelivery,
    },
    ScenarioSpec {
        name: "lsp-signer-faults",
        scenario: Scenario::LspSignerFaults,
    },
    ScenarioSpec {
        name: "single-path-double-pay",
        scenario: Scenario::SinglePathDoublePay,
    },
    ScenarioSpec {
        name: "lsp-signer-adversarial",
        scenario: Scenario::LspSignerAdversarial,
    },
    ScenarioSpec {
        name: "force-close-adversarial",
        scenario: Scenario::ForceCloseAdversarial,
    },
    ScenarioSpec {
        name: "udt-multihop",
        scenario: Scenario::UdtMultihop,
    },
    ScenarioSpec {
        name: "liveness-hang-auto-force-close",
        scenario: Scenario::LivenessHangAndAutoForceClose,
    },
    ScenarioSpec {
        name: "sdk-permanent-refusal-escape",
        scenario: Scenario::SdkPermanentRefusalAndEscape,
    },
    ScenarioSpec {
        name: "shutdown-escalation-race",
        scenario: Scenario::ShutdownEscalationAndRace,
    },
    ScenarioSpec {
        name: "peer-protocol-dos-flood",
        scenario: Scenario::PeerProtocolDosAndFlood,
    },
    ScenarioSpec {
        name: "gossip-net-security-regressions",
        scenario: Scenario::GossipNetSecurityRegressions,
    },
    ScenarioSpec {
        name: "network-types-security-regressions",
        scenario: Scenario::NetworkTypesSecurityRegressions,
    },
    ScenarioSpec {
        name: "lsp-rpc-buffer-dos",
        scenario: Scenario::LspRpcAndBufferDos,
    },
    ScenarioSpec {
        name: "byzantine-stale-tamper",
        scenario: Scenario::ByzantineStaleAndTamper,
    },
    ScenarioSpec {
        name: "adversarial-exhaustion-races",
        scenario: Scenario::AdversarialExhaustionAndRaces,
    },
    ScenarioSpec {
        name: "lsp-adversarial-exhaustion",
        scenario: Scenario::LspAdversarialExhaustion,
    },
    ScenarioSpec {
        name: "protocol-state-machine-fuzz",
        scenario: Scenario::ProtocolStateMachineFuzz,
    },
    ScenarioSpec {
        name: "subsystem-suite",
        scenario: Scenario::SubsystemSuite,
    },
    ScenarioSpec {
        name: "historical-p0",
        scenario: Scenario::HistoricalP0Regressions,
    },
    ScenarioSpec {
        name: "lsp-cross-tenant-delivery-isolation",
        scenario: Scenario::LspCrossTenantDeliveryIsolation,
    },
    ScenarioSpec {
        name: "lsp-active-tenant-lru-eviction",
        scenario: Scenario::LspActiveTenantLruEviction,
    },
    ScenarioSpec {
        name: "rpc-watchtower-notify-spoofing",
        scenario: Scenario::RpcWatchtowerNotifySpoofing,
    },
    ScenarioSpec {
        name: "watchtower-terminal-sweep-pending-htlc",
        scenario: Scenario::WatchtowerTerminalSweepPendingHtlc,
    },
    ScenarioSpec {
        name: "watchtower-combined-terminal-witness",
        scenario: Scenario::WatchtowerCombinedTerminalWitness,
    },
    ScenarioSpec {
        name: "cch-zero-cltv-limit",
        scenario: Scenario::CchZeroCltvLimit,
    },
    ScenarioSpec {
        name: "cch-payment-source-isolation",
        scenario: Scenario::CchPaymentSourceIsolation,
    },
    ScenarioSpec {
        name: "cch-tracker-starvation-and-receive-nonblocking",
        scenario: Scenario::CchTrackerStarvationAndReceiveNonblocking,
    },
    ScenarioSpec {
        name: "amountless-mpp-partial-onchain",
        scenario: Scenario::AmountlessMppPartialOnchain,
    },
    ScenarioSpec {
        name: "hold-expiry-split-write-crash",
        scenario: Scenario::HoldExpirySplitWriteCrash,
    },
    ScenarioSpec {
        name: "cch-restart-accepted-eviction",
        scenario: Scenario::CchRestartAcceptedEviction,
    },
    ScenarioSpec {
        name: "cch-send-btc-force-close-reorg",
        scenario: Scenario::CchSendBtcForceCloseReorg,
    },
    ScenarioSpec {
        name: "gossip-stale-spent-announcement",
        scenario: Scenario::GossipStaleSpentAnnouncement,
    },
    ScenarioSpec {
        name: "lsp-eviction-start-failure",
        scenario: Scenario::LspEvictionStartFailure,
    },
    ScenarioSpec {
        name: "onchain-watchtower-reorg-resweep",
        scenario: Scenario::OnchainWatchtowerReorgResweep,
    },
    ScenarioSpec {
        name: "onchain-timeout-preimage-race",
        scenario: Scenario::OnchainTimeoutPreimageRace,
    },
    ScenarioSpec {
        name: "pr-1904-tlc-slot-routing",
        scenario: Scenario::Pr1904TlcSlotRouting,
    },
    ScenarioSpec {
        name: "pr-1888-private-addr-gossip",
        scenario: Scenario::Pr1888PrivateAddrGossip,
    },
    ScenarioSpec {
        name: "pr-1893-list-channels-removed-tlc",
        scenario: Scenario::Pr1893ListChannelsRemovedTlc,
    },
    ScenarioSpec {
        name: "pr-1830-review-hardening",
        scenario: Scenario::Pr1830ReviewHardening,
    },
    ScenarioSpec {
        name: "pr-1831-review-hardening",
        scenario: Scenario::Pr1831ReviewHardening,
    },
    ScenarioSpec {
        name: "pr-1827-and-draft-fixes",
        scenario: Scenario::Pr1827AndDraftFixes,
    },
    ScenarioSpec {
        name: "extreme-high-density-htlc-force-close",
        scenario: Scenario::ExtremeHighDensityHtlcForceClose,
    },
    ScenarioSpec {
        name: "extreme-deep-reorg-multi-channel",
        scenario: Scenario::ExtremeDeepReorgMultiChannel,
    },
    ScenarioSpec {
        name: "extreme-cascade-force-close-split-brain-rbf",
        scenario: Scenario::ExtremeCascadeForceCloseSplitBrainRbf,
    },
    ScenarioSpec {
        name: "extreme-clock-skew-eclipse-conflicting-rpc",
        scenario: Scenario::ExtremeClockSkewEclipseConflictingRpc,
    },
    ScenarioSpec {
        name: "pr-1767-concurrent-overpay-hold",
        scenario: Scenario::Pr1767ConcurrentOverpayHold,
    },
    ScenarioSpec {
        name: "pr-1900-mpp-restart-first-hop",
        scenario: Scenario::Pr1900MppRestartFirstHop,
    },
    ScenarioSpec {
        name: "pr-1532-invalid-channel-msg-ban",
        scenario: Scenario::Pr1532InvalidChannelMsgBan,
    },
    ScenarioSpec {
        name: "pr-1851-premature-party-settlement",
        scenario: Scenario::Pr1851PrematurePartySettlement,
    },
    ScenarioSpec {
        name: "write-boundary-sweep",
        scenario: Scenario::WriteBoundarySweep,
    },
    ScenarioSpec {
        name: "hardening-split-write-hold-crash",
        scenario: Scenario::HardeningProbe(HardeningProbe::SplitWriteHoldCrash),
    },
    ScenarioSpec {
        name: "hardening-offer-collision-watchtower",
        scenario: Scenario::HardeningProbe(HardeningProbe::OfferCollisionWatchtower),
    },
    ScenarioSpec {
        name: "hardening-manual-accept-default-ttl",
        scenario: Scenario::HardeningProbe(HardeningProbe::ManualAcceptDefaultTtl),
    },
    ScenarioSpec {
        name: "hardening-offline-syncing-no-false-close",
        scenario: Scenario::HardeningProbe(
            HardeningProbe::OfflineSyncingDisconnectNoFalseForceClose,
        ),
    },
    ScenarioSpec {
        name: "hardening-same-number-resign-deadline",
        scenario: Scenario::HardeningProbe(HardeningProbe::SameNumberResignPreservesDeadline),
    },
    ScenarioSpec {
        name: "hardening-finalized-hosted-tenant-idle",
        scenario: Scenario::HardeningProbe(HardeningProbe::FinalizedForceCloseHostedTenantIdle),
    },
    ScenarioSpec {
        name: "hardening-upstream-force-close-preimage-relay",
        scenario: Scenario::HardeningProbe(HardeningProbe::UpstreamForceClosePreimageRelay),
    },
    ScenarioSpec {
        name: "hardening-coop-close-reorg-preserves-watch",
        scenario: Scenario::HardeningProbe(HardeningProbe::CoopCloseReorgPreservesWatch),
    },
    ScenarioSpec {
        name: "hardening-mpp-split-write-hold-recovery",
        scenario: Scenario::HardeningProbe(HardeningProbe::MppSplitWriteHoldRecovery),
    },
    ScenarioSpec {
        name: "hardening-independent-commit-shutdown-deadlines",
        scenario: Scenario::HardeningProbe(HardeningProbe::IndependentCommitAndShutdownDeadlines),
    },
    ScenarioSpec {
        name: "hardening-external-signer-resign-deadline",
        scenario: Scenario::HardeningProbe(HardeningProbe::ExternalSignerResignPreservesDeadline),
    },
    ScenarioSpec {
        name: "hardening-hosted-tenant-pending-delivery-eviction",
        scenario: Scenario::HardeningProbe(
            HardeningProbe::HostedTenantPendingDeliveryBlocksEviction,
        ),
    },
    ScenarioSpec {
        name: "hardening-orphan-hold-row-cleaned-restart",
        scenario: Scenario::HardeningProbe(HardeningProbe::OrphanHoldRowCleanedAfterRestart),
    },
    ScenarioSpec {
        name: "hardening-single-close-notification",
        scenario: Scenario::HardeningProbe(
            HardeningProbe::SingleCloseNotificationOnDualObservation,
        ),
    },
    ScenarioSpec {
        name: "hardening-expired-offer-direct-accept",
        scenario: Scenario::HardeningProbe(HardeningProbe::ExpiredOfferRejectedOnDirectAccept),
    },
    ScenarioSpec {
        name: "hardening-sdk-oversized-snapshot-refund",
        scenario: Scenario::HardeningProbe(
            HardeningProbe::SdkOversizedSnapshotBoundedBeforeRefundScan,
        ),
    },
    ScenarioSpec {
        name: "hardening-cross-asset-force-close-mpp-settlement",
        scenario: Scenario::HardeningProbe(HardeningProbe::CrossAssetForceCloseMppSettlement),
    },
    ScenarioSpec {
        name: "hardening-shutdown-hold-invoice-expired-settle",
        scenario: Scenario::HardeningProbe(HardeningProbe::ShutdownHoldInvoiceExpiredSettle),
    },
    ScenarioSpec {
        name: "hardening-pre-validation-store-writes-hold-preimage",
        scenario: Scenario::HardeningProbe(HardeningProbe::PreValidationStoreWritesAndHoldPreimage),
    },
    ScenarioSpec {
        name: "hardening-unbounded-commitment-fee-rate-blocks-shutdown",
        scenario: Scenario::HardeningProbe(
            HardeningProbe::UnboundedCommitmentFeeRateBlocksShutdown,
        ),
    },
    ScenarioSpec {
        name: "hardening-oversized-peer-close-script-inflates-fee",
        scenario: Scenario::HardeningProbe(HardeningProbe::OversizedPeerCloseScriptInflatesFee),
    },
    ScenarioSpec {
        name: "hardening-stale-channel-hold-recovery",
        scenario: Scenario::HardeningProbe(HardeningProbe::StaleChannelHoldRecovery),
    },
    ScenarioSpec {
        name: "hardening-partial-mpp-preimage-leak",
        scenario: Scenario::HardeningProbe(HardeningProbe::PartialMppPreimageLeak),
    },
    ScenarioSpec {
        name: "hardening-single-path-queued-fail-winner-recovery",
        scenario: Scenario::HardeningProbe(HardeningProbe::SinglePathQueuedFailWinnerRecovery),
    },
    ScenarioSpec {
        name: "hardening-lsp-evict-during-coop-close",
        scenario: Scenario::HardeningProbe(HardeningProbe::LspEvictDuringCoopClose),
    },
    ScenarioSpec {
        name: "hardening-stopped-channel-hold-expiry-loop",
        scenario: Scenario::HardeningProbe(HardeningProbe::StoppedChannelHoldExpiryLoop),
    },
    ScenarioSpec {
        name: "hardening-actorless-close-watchtower-leak",
        scenario: Scenario::HardeningProbe(HardeningProbe::ActorlessCloseWatchtowerLeak),
    },
    ScenarioSpec {
        name: "hardening-rpc-notification-silent",
        scenario: Scenario::HardeningProbe(HardeningProbe::RpcNotificationSilent),
    },
    ScenarioSpec {
        name: "hardening-gossip-reorg-spent-funding-cell",
        scenario: Scenario::HardeningProbe(HardeningProbe::GossipReorgSpentFundingCell),
    },
    ScenarioSpec {
        name: "hardening-cch-lnd-capacity-eviction",
        scenario: Scenario::HardeningProbe(HardeningProbe::CchLndCapacityEviction),
    },
];

/// Look up a declarative [`ScenarioSpec`] by its canonical fixture name.
pub fn find_scenario_spec(name: &str) -> Option<&'static ScenarioSpec> {
    SCENARIO_SPECS.iter().find(|spec| spec.name == name)
}
