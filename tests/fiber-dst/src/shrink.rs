//! Deterministic random-seed shrinker and regression corpus loader for `fiber-dst`.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use anyhow::{bail, ensure, Context, Result};

use crate::{run_with_report, HardeningProbe, RandomFaultPolicy, Scenario};

/// Minimized reproduction parameters produced by [`shrink_random_seed`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShrinkResult {
    pub seed: u64,
    pub payments: usize,
    pub phases: usize,
    pub fault_policy: RandomFaultPolicy,
    pub lsp: bool,
    pub error: String,
    pub attempts: usize,
}

impl ShrinkResult {
    /// Emit a copy-pasteable `fiber-dst random ...` reproduction command.
    pub fn cli_command(&self) -> String {
        let policy = match self.fault_policy {
            RandomFaultPolicy::Windows => "",
            RandomFaultPolicy::Continuous => " --chaos",
            RandomFaultPolicy::Payments => " --chaos-payments",
        };
        let lsp_flag = if self.lsp { "" } else { " --no-lsp" };
        format!(
            "fiber-dst random {} --payments {} --phases {}{}{}",
            self.seed, self.payments, self.phases, policy, lsp_flag
        )
    }
}

/// Normalize an error message into a stable failure-class signature so shrinking never drifts
/// onto a different, unrelated failure (e.g., an `assert_coverage()` vacuous-fault error).
pub fn error_signature(err: &str) -> String {
    let first_line = err.lines().next().unwrap_or(err).trim();
    let mut out = String::with_capacity(first_line.len());
    let mut chars = first_line.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '0' && chars.peek() == Some(&'x') {
            chars.next();
            while chars.peek().is_some_and(|ch| ch.is_ascii_hexdigit()) {
                chars.next();
            }
            out.push_str("<HEX>");
        } else if c.is_ascii_digit() {
            let mut hex_len = 1usize;
            let mut had_alpha = false;
            while let Some(&next) = chars.peek() {
                if next.is_ascii_hexdigit() {
                    if next.is_ascii_alphabetic() {
                        had_alpha = true;
                    }
                    hex_len += 1;
                    chars.next();
                } else {
                    break;
                }
            }
            if had_alpha && hex_len >= 8 {
                out.push_str("<HEX>");
            } else {
                out.push_str("<N>");
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn fault_policy_tag(policy: RandomFaultPolicy) -> u8 {
    match policy {
        RandomFaultPolicy::Windows => 0,
        RandomFaultPolicy::Payments => 1,
        RandomFaultPolicy::Continuous => 2,
    }
}

/// Binary-search smaller `(payments, phases, fault_policy, lsp)` parameters for a failing random
/// seed using `predicate` (which returns `Err(msg)` on failure and `Ok(())` on pass).
/// Only accepts smaller candidates whose failure matches the original failure signature.
pub fn shrink_with_predicate<F>(
    seed: u64,
    initial_payments: usize,
    initial_phases: usize,
    initial_policy: RandomFaultPolicy,
    initial_lsp: bool,
    mut predicate: F,
) -> Result<ShrinkResult>
where
    F: FnMut(usize, usize, RandomFaultPolicy, bool) -> Result<()>,
{
    ensure!(
        initial_phases > 0 && initial_phases <= initial_payments,
        "shrink requires 1 <= phases <= payments"
    );
    let mut attempts = 1usize;
    let initial_err = match predicate(
        initial_payments,
        initial_phases,
        initial_policy,
        initial_lsp,
    ) {
        Ok(()) => bail!("initial configuration passed; nothing to shrink"),
        Err(err) => err.root_cause().to_string(),
    };
    let initial_sig = error_signature(&initial_err);
    let mut cache: HashMap<(usize, usize, u8, bool), Option<String>> = HashMap::new();
    cache.insert(
        (
            initial_payments,
            initial_phases,
            fault_policy_tag(initial_policy),
            initial_lsp,
        ),
        Some(initial_err.clone()),
    );

    let mut eval_matching =
        |payments: usize, phases: usize, policy: RandomFaultPolicy, lsp: bool| -> Option<String> {
            let key = (payments, phases, fault_policy_tag(policy), lsp);
            if let Some(cached) = cache.get(&key) {
                return cached.clone();
            }
            attempts += 1;
            let matched = match predicate(payments, phases, policy, lsp) {
                Err(err) => {
                    let text = err.root_cause().to_string();
                    (error_signature(&text) == initial_sig).then_some(text)
                }
                Ok(()) => None,
            };
            cache.insert(key, matched.clone());
            matched
        };

    let mut best_payments = initial_payments;
    let mut best_phases = initial_phases;
    let mut best_policy = initial_policy;
    let mut best_lsp = initial_lsp;
    let mut best_err = initial_err;

    // 1. Try disabling LSP if currently enabled.
    if best_lsp {
        if let Some(text) = eval_matching(best_payments, best_phases, best_policy, false) {
            best_lsp = false;
            best_err = text;
        }
    }

    // 2. Try simpler fault policies (`Windows` < `Payments` < `Continuous`).
    let simpler_policies: &[RandomFaultPolicy] = match best_policy {
        RandomFaultPolicy::Continuous => &[RandomFaultPolicy::Windows, RandomFaultPolicy::Payments],
        RandomFaultPolicy::Payments => &[RandomFaultPolicy::Windows],
        RandomFaultPolicy::Windows => &[],
    };
    for &candidate_policy in simpler_policies {
        if let Some(text) = eval_matching(best_payments, best_phases, candidate_policy, best_lsp) {
            best_policy = candidate_policy;
            best_err = text;
            break;
        }
    }

    // 3. Galloping (exponential) + binary search for minimum `payments` in `[1, best_payments]`.
    //    Probing `1, 2, 4, ... < best_payments` first avoids expensive large-parameter runs
    //    when the failure reproduces at small payment counts.
    if best_payments > 1 {
        let mut lo = 1usize;
        let mut hi = best_payments;
        let mut probe = 1usize;
        while probe < hi {
            let cand_phases = best_phases.min(probe);
            if let Some(text) = eval_matching(probe, cand_phases, best_policy, best_lsp) {
                best_payments = probe;
                best_phases = cand_phases;
                best_err = text;
                hi = probe;
                break;
            }
            lo = probe + 1;
            probe = probe.saturating_mul(2);
        }
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let cand_phases = best_phases.min(mid);
            if let Some(text) = eval_matching(mid, cand_phases, best_policy, best_lsp) {
                best_payments = mid;
                best_phases = cand_phases;
                best_err = text;
                hi = mid;
            } else {
                lo = mid + 1;
            }
        }
    }

    // 4. Galloping + binary search for minimum `phases` in `[1, best_phases]`.
    if best_phases > 1 {
        let mut p_lo = 1usize;
        let mut p_hi = best_phases;
        let mut probe = 1usize;
        while probe < p_hi {
            if let Some(text) = eval_matching(best_payments, probe, best_policy, best_lsp) {
                best_phases = probe;
                best_err = text;
                p_hi = probe;
                break;
            }
            p_lo = probe + 1;
            probe = probe.saturating_mul(2);
        }
        while p_lo < p_hi {
            let mid = p_lo + (p_hi - p_lo) / 2;
            if let Some(text) = eval_matching(best_payments, mid, best_policy, best_lsp) {
                best_phases = mid;
                best_err = text;
                p_hi = mid;
            } else {
                p_lo = mid + 1;
            }
        }
    }

    Ok(ShrinkResult {
        seed,
        payments: best_payments,
        phases: best_phases,
        fault_policy: best_policy,
        lsp: best_lsp,
        error: best_err,
        attempts,
    })
}

/// Structured delta-debugging (`ddmin`) result minimizing an arbitrary slice of fault
/// events, workload operations, or topology edges while preserving the exact failure signature.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DdminResult<T> {
    pub minimal: Vec<T>,
    pub error: String,
    pub attempts: usize,
}

/// Zeller's `ddmin` delta-debugging algorithm over a sequence of structured elements
/// (fault windows, operation schedules, or graph edges).
///
/// Only accepts reduced subsets whose error matches the original `error_signature()` so
/// shrinking can never drift onto an unrelated error (such as telemetry coverage failure).
pub fn shrink_sequence_ddmin<T, F>(items: &[T], mut predicate: F) -> Result<DdminResult<T>>
where
    T: Clone,
    F: FnMut(&[T]) -> Result<()>,
{
    let mut attempts = 1usize;
    let initial_err = match predicate(items) {
        Ok(()) => bail!("initial sequence passed; nothing to shrink"),
        Err(err) => err.root_cause().to_string(),
    };
    let initial_sig = error_signature(&initial_err);
    let mut current: Vec<usize> = (0..items.len()).collect();
    let mut best_err = initial_err;
    let mut tested: HashSet<Vec<usize>> = HashSet::new();
    tested.insert(current.clone());
    let mut n = 2usize;
    let mut complement_offset = 0usize;

    let mut try_candidate = |candidate: &[usize],
                             attempts: &mut usize,
                             tested: &mut HashSet<Vec<usize>>|
     -> Option<String> {
        if tested.contains(candidate) {
            return None;
        }
        tested.insert(candidate.to_vec());
        *attempts += 1;
        let materialized: Vec<T> = candidate.iter().map(|&i| items[i].clone()).collect();
        match predicate(&materialized) {
            Err(err) => {
                let text = err.root_cause().to_string();
                (error_signature(&text) == initial_sig).then_some(text)
            }
            Ok(()) => None,
        }
    };

    while current.len() >= 2 {
        let len = current.len();
        let parts = n.min(len);
        let base_chunk = len / parts;
        let remainder = len % parts;
        let chunk_bounds = |idx: usize| -> (usize, usize) {
            let start = idx * base_chunk + idx.min(remainder);
            let size = base_chunk + usize::from(idx < remainder);
            (start, start + size)
        };
        let mut reduced = false;

        // 1. Try each individual chunk (reduce to subset).
        for idx in 0..parts {
            let (start, end) = chunk_bounds(idx);
            let candidate = &current[start..end];
            if candidate.len() == len {
                continue;
            }
            if let Some(text) = try_candidate(candidate, &mut attempts, &mut tested) {
                current = candidate.to_vec();
                best_err = text;
                n = 2;
                complement_offset = 0;
                reduced = true;
                break;
            }
        }
        if reduced {
            continue;
        }

        // 2. Try each complement (remove one chunk at a time). Skip when `parts == 2` since
        //    the two complements are identical to the two chunks tested above.
        if parts > 2 {
            let start_offset = complement_offset % parts;
            for step in 0..parts {
                let idx = (start_offset + step) % parts;
                let (start, end) = chunk_bounds(idx);
                if start == 0 && end == len {
                    continue;
                }
                let mut complement = Vec::with_capacity(len - (end - start));
                complement.extend_from_slice(&current[..start]);
                complement.extend_from_slice(&current[end..]);
                if let Some(text) = try_candidate(&complement, &mut attempts, &mut tested) {
                    current = complement;
                    best_err = text;
                    n = (parts - 1).max(2);
                    complement_offset = idx;
                    reduced = true;
                    break;
                }
            }
        }
        if !reduced {
            if parts >= len {
                break;
            }
            n = (parts * 2).min(len);
            complement_offset = 0;
        }
    }

    // Finally check if the empty sequence already reproduces the same failure signature.
    if current.len() == 1 {
        if let Some(text) = try_candidate(&[], &mut attempts, &mut tested) {
            current.clear();
            best_err = text;
        }
    }

    let minimal: Vec<T> = current.into_iter().map(|i| items[i].clone()).collect();
    Ok(DdminResult {
        minimal,
        error: best_err,
        attempts,
    })
}

/// Shrink a failing `Scenario::Random` seed directly against the real simulation runner.
/// Never conflates unrelated `assert_coverage()` telemetry errors with a protocol/oracle failure.
pub fn shrink_random_seed(
    seed: u64,
    payments: usize,
    phases: usize,
    fault_policy: RandomFaultPolicy,
    lsp: bool,
) -> Result<ShrinkResult> {
    let initial = run_with_report(
        Scenario::Random {
            payments,
            phases,
            fault_policy,
            lsp,
        },
        seed,
    );
    let shrink_coverage_only = matches!(&initial, Ok(out) if out.report.assert_coverage().is_err());
    // Reuse the initial full-size run inside `shrink_with_predicate` instead of executing the
    // most expensive simulation twice.
    let mut cached_initial = Some(initial);
    shrink_with_predicate(
        seed,
        payments,
        phases,
        fault_policy,
        lsp,
        |p, ph, pol, has_lsp| {
            let out = if (p, ph, pol, has_lsp) == (payments, phases, fault_policy, lsp) {
                if let Some(res) = cached_initial.take() {
                    res?
                } else {
                    run_with_report(
                        Scenario::Random {
                            payments: p,
                            phases: ph,
                            fault_policy: pol,
                            lsp: has_lsp,
                        },
                        seed,
                    )?
                }
            } else {
                run_with_report(
                    Scenario::Random {
                        payments: p,
                        phases: ph,
                        fault_policy: pol,
                        lsp: has_lsp,
                    },
                    seed,
                )?
            };
            if shrink_coverage_only {
                out.report.assert_coverage()
            } else {
                Ok(())
            }
        },
    )
}

/// One parsed line from `corpus/regressions.corpus`.
#[derive(Clone, Debug)]
pub struct CorpusEntry {
    pub label: String,
    pub scenario: Scenario,
    pub seed: u64,
    pub is_fixture: bool,
    pub note: String,
}

/// Resolve a named DST fixture string (matching `tests/replay.rs`) into a [`Scenario`].
pub fn parse_fixture_scenario(name: &str) -> Result<Scenario> {
    Ok(match name {
        "watchtower-settlement" => Scenario::WatchtowerSettlement,
        "watchtower-superseded" => Scenario::WatchtowerSuperseded,
        "crash-before-ack" => Scenario::CrashBeforeAck,
        "two-node-faults" => Scenario::TwoNodeFaults,
        "swarm" => Scenario::Swarm,
        "faults" => Scenario::Faults,
        "multihop" => Scenario::Multihop,
        "mpp" => Scenario::Mpp,
        "funding-abort-recovery" => Scenario::FundingAbortRecovery,
        "funding-signature-replay" => Scenario::FundingSignatureReplay,
        "parallel-funding" => Scenario::ParallelFunding { mixed: false },
        "channel-id-rewrite-sync" => Scenario::ChannelIdRewrite {
            after_commit: false,
        },
        "channel-id-rewrite-crash" => Scenario::ChannelIdRewrite { after_commit: true },
        "parallel-funding-cleanup" => Scenario::ParallelFundingCleanup,
        "parallel-funding-abort" => Scenario::ParallelFunding { mixed: true },
        "lsp-offline-delivery" => Scenario::LspOfflineDelivery,
        "lsp-signer-faults" => Scenario::LspSignerFaults,
        "single-path-double-pay" => Scenario::SinglePathDoublePay,
        "lsp-signer-adversarial" => Scenario::LspSignerAdversarial,
        "force-close-adversarial" => Scenario::ForceCloseAdversarial,
        "udt-multihop" => Scenario::UdtMultihop,
        "liveness-hang-auto-force-close" => Scenario::LivenessHangAndAutoForceClose,
        "sdk-permanent-refusal-escape" => Scenario::SdkPermanentRefusalAndEscape,
        "shutdown-escalation-race" => Scenario::ShutdownEscalationAndRace,
        "peer-protocol-dos-flood" => Scenario::PeerProtocolDosAndFlood,
        "gossip-net-security-regressions" => Scenario::GossipNetSecurityRegressions,
        "network-types-security-regressions" => Scenario::NetworkTypesSecurityRegressions,
        "lsp-rpc-buffer-dos" => Scenario::LspRpcAndBufferDos,
        "byzantine-stale-tamper" => Scenario::ByzantineStaleAndTamper,
        "adversarial-exhaustion-races" => Scenario::AdversarialExhaustionAndRaces,
        "lsp-adversarial-exhaustion" => Scenario::LspAdversarialExhaustion,
        "protocol-state-machine-fuzz" => Scenario::ProtocolStateMachineFuzz,
        "subsystem-suite" => Scenario::SubsystemSuite,
        "historical-p0" => Scenario::HistoricalP0Regressions,
        "lsp-cross-tenant-delivery-isolation" => Scenario::LspCrossTenantDeliveryIsolation,
        "lsp-active-tenant-lru-eviction" => Scenario::LspActiveTenantLruEviction,
        "rpc-watchtower-notify-spoofing" => Scenario::RpcWatchtowerNotifySpoofing,
        "watchtower-terminal-sweep-pending-htlc" => Scenario::WatchtowerTerminalSweepPendingHtlc,
        "watchtower-combined-terminal-witness" => Scenario::WatchtowerCombinedTerminalWitness,
        "cch-zero-cltv-limit" => Scenario::CchZeroCltvLimit,
        "cch-payment-source-isolation" => Scenario::CchPaymentSourceIsolation,
        "cch-tracker-starvation-and-receive-nonblocking" => {
            Scenario::CchTrackerStarvationAndReceiveNonblocking
        }
        "amountless-mpp-partial-onchain" => Scenario::AmountlessMppPartialOnchain,
        "hold-expiry-split-write-crash" => Scenario::HoldExpirySplitWriteCrash,
        "cch-restart-accepted-eviction" => Scenario::CchRestartAcceptedEviction,
        "cch-send-btc-force-close-reorg" => Scenario::CchSendBtcForceCloseReorg,
        "gossip-stale-spent-announcement" => Scenario::GossipStaleSpentAnnouncement,
        "lsp-eviction-start-failure" => Scenario::LspEvictionStartFailure,
        "onchain-watchtower-reorg-resweep" => Scenario::OnchainWatchtowerReorgResweep,
        "onchain-timeout-preimage-race" => Scenario::OnchainTimeoutPreimageRace,
        "write-boundary-sweep" => Scenario::WriteBoundarySweep,
        "hardening-split-write-hold-crash" => {
            Scenario::HardeningProbe(HardeningProbe::SplitWriteHoldCrash)
        }
        "hardening-offer-collision-watchtower" => {
            Scenario::HardeningProbe(HardeningProbe::OfferCollisionWatchtower)
        }
        "hardening-manual-accept-default-ttl" => {
            Scenario::HardeningProbe(HardeningProbe::ManualAcceptDefaultTtl)
        }
        "hardening-offline-syncing-no-false-close" => {
            Scenario::HardeningProbe(HardeningProbe::OfflineSyncingDisconnectNoFalseForceClose)
        }
        "hardening-same-number-resign-deadline" => {
            Scenario::HardeningProbe(HardeningProbe::SameNumberResignPreservesDeadline)
        }
        "hardening-finalized-hosted-tenant-idle" => {
            Scenario::HardeningProbe(HardeningProbe::FinalizedForceCloseHostedTenantIdle)
        }
        "hardening-upstream-force-close-preimage-relay" => {
            Scenario::HardeningProbe(HardeningProbe::UpstreamForceClosePreimageRelay)
        }
        "hardening-coop-close-reorg-preserves-watch" => {
            Scenario::HardeningProbe(HardeningProbe::CoopCloseReorgPreservesWatch)
        }
        "hardening-mpp-split-write-hold-recovery" => {
            Scenario::HardeningProbe(HardeningProbe::MppSplitWriteHoldRecovery)
        }
        "hardening-independent-commit-shutdown-deadlines" => {
            Scenario::HardeningProbe(HardeningProbe::IndependentCommitAndShutdownDeadlines)
        }
        "hardening-external-signer-resign-deadline" => {
            Scenario::HardeningProbe(HardeningProbe::ExternalSignerResignPreservesDeadline)
        }
        "hardening-hosted-tenant-pending-delivery-eviction" => {
            Scenario::HardeningProbe(HardeningProbe::HostedTenantPendingDeliveryBlocksEviction)
        }
        "hardening-orphan-hold-row-cleaned-restart" => {
            Scenario::HardeningProbe(HardeningProbe::OrphanHoldRowCleanedAfterRestart)
        }
        "hardening-single-close-notification" => {
            Scenario::HardeningProbe(HardeningProbe::SingleCloseNotificationOnDualObservation)
        }
        "hardening-expired-offer-direct-accept" => {
            Scenario::HardeningProbe(HardeningProbe::ExpiredOfferRejectedOnDirectAccept)
        }
        "hardening-sdk-oversized-snapshot-refund" => {
            Scenario::HardeningProbe(HardeningProbe::SdkOversizedSnapshotBoundedBeforeRefundScan)
        }
        "hardening-cross-asset-force-close-mpp-settlement" => {
            Scenario::HardeningProbe(HardeningProbe::CrossAssetForceCloseMppSettlement)
        }
        "hardening-shutdown-hold-invoice-expired-settle" => {
            Scenario::HardeningProbe(HardeningProbe::ShutdownHoldInvoiceExpiredSettle)
        }
        "hardening-pre-validation-store-writes-hold-preimage" => {
            Scenario::HardeningProbe(HardeningProbe::PreValidationStoreWritesAndHoldPreimage)
        }
        "hardening-unbounded-commitment-fee-rate-blocks-shutdown" => {
            Scenario::HardeningProbe(HardeningProbe::UnboundedCommitmentFeeRateBlocksShutdown)
        }
        "hardening-oversized-peer-close-script-inflates-fee" => {
            Scenario::HardeningProbe(HardeningProbe::OversizedPeerCloseScriptInflatesFee)
        }
        "hardening-stale-channel-hold-recovery" => {
            Scenario::HardeningProbe(HardeningProbe::StaleChannelHoldRecovery)
        }
        "hardening-partial-mpp-preimage-leak" => {
            Scenario::HardeningProbe(HardeningProbe::PartialMppPreimageLeak)
        }
        "hardening-single-path-queued-fail-winner-recovery" => {
            Scenario::HardeningProbe(HardeningProbe::SinglePathQueuedFailWinnerRecovery)
        }
        "hardening-lsp-evict-during-coop-close" => {
            Scenario::HardeningProbe(HardeningProbe::LspEvictDuringCoopClose)
        }
        "hardening-stopped-channel-hold-expiry-loop" => {
            Scenario::HardeningProbe(HardeningProbe::StoppedChannelHoldExpiryLoop)
        }
        "hardening-actorless-close-watchtower-leak" => {
            Scenario::HardeningProbe(HardeningProbe::ActorlessCloseWatchtowerLeak)
        }
        "hardening-rpc-notification-silent" => {
            Scenario::HardeningProbe(HardeningProbe::RpcNotificationSilent)
        }
        "hardening-gossip-reorg-spent-funding-cell" => {
            Scenario::HardeningProbe(HardeningProbe::GossipReorgSpentFundingCell)
        }
        "hardening-cch-lnd-capacity-eviction" => {
            Scenario::HardeningProbe(HardeningProbe::CchLndCapacityEviction)
        }
        other => bail!("unknown corpus fixture scenario: {other}"),
    })
}

/// Parse a regression corpus file (`<kind> <args...> [# note]`).
pub fn load_corpus(path: &Path) -> Result<Vec<CorpusEntry>> {
    let contents =
        std::fs::read_to_string(path).with_context(|| format!("read corpus {}", path.display()))?;
    parse_corpus(&contents)
}

/// Parse regression corpus text lines into structured [`CorpusEntry`] values.
pub fn parse_corpus(contents: &str) -> Result<Vec<CorpusEntry>> {
    let mut entries = Vec::new();
    for (line_idx, raw_line) in contents.lines().enumerate() {
        let line_no = line_idx + 1;
        let (body, note) = match raw_line.split_once('#') {
            Some((b, n)) => (b.trim(), n.trim().to_owned()),
            None => (raw_line.trim(), String::new()),
        };
        if body.is_empty() {
            continue;
        }
        let tokens: Vec<&str> = body.split_whitespace().collect();
        match tokens.first().copied() {
            Some("fixture") => {
                ensure!(
                    tokens.len() == 3,
                    "corpus line {line_no}: expected `fixture <name> <seed>`"
                );
                let name = tokens[1];
                let seed: u64 = tokens[2]
                    .parse()
                    .with_context(|| format!("corpus line {line_no}: invalid seed"))?;
                let scenario = parse_fixture_scenario(name)?;
                entries.push(CorpusEntry {
                    label: format!("fixture {name} {seed}"),
                    scenario,
                    seed,
                    is_fixture: true,
                    note,
                });
            }
            Some("random") => {
                ensure!(
                    tokens.len() >= 2,
                    "corpus line {line_no}: expected `random <seed> [flags...]`"
                );
                let seed: u64 = tokens[1]
                    .parse()
                    .with_context(|| format!("corpus line {line_no}: invalid seed"))?;
                let mut payments = 128usize;
                let mut phases = 8usize;
                let mut fault_policy = RandomFaultPolicy::Windows;
                let mut lsp = true;
                let mut i = 2;
                while i < tokens.len() {
                    match tokens[i] {
                        "--payments" => {
                            i += 1;
                            payments = tokens
                                .get(i)
                                .with_context(|| {
                                    format!("corpus line {line_no}: missing --payments")
                                })?
                                .parse()?;
                        }
                        "--phases" => {
                            i += 1;
                            phases = tokens
                                .get(i)
                                .with_context(|| {
                                    format!("corpus line {line_no}: missing --phases")
                                })?
                                .parse()?;
                        }
                        "--chaos" => fault_policy = RandomFaultPolicy::Continuous,
                        "--chaos-payments" => fault_policy = RandomFaultPolicy::Payments,
                        "--no-lsp" => lsp = false,
                        other => bail!("corpus line {line_no}: unexpected token `{other}`"),
                    }
                    i += 1;
                }
                entries.push(CorpusEntry {
                    label: body.to_owned(),
                    scenario: Scenario::Random {
                        payments,
                        phases,
                        fault_policy,
                        lsp,
                    },
                    seed,
                    is_fixture: false,
                    note,
                });
            }
            Some(other) => bail!("corpus line {line_no}: unknown entry kind `{other}`"),
            None => {}
        }
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use anyhow::bail;

    use super::{parse_corpus, shrink_sequence_ddmin, shrink_with_predicate};
    use crate::RandomFaultPolicy;

    #[test]
    fn ddmin_extracts_minimal_fault_interaction_without_signature_drift() {
        // 16 fault actions; the target bug triggers iff BOTH fault #3 ("crash:B") and
        // fault #11 ("sqlite:WriteIo:C") are present, while removing fault #0 triggers an
        // unrelated telemetry error that ddmin must reject.
        let schedule: Vec<String> = (0..16).map(|i| format!("fault-{i}")).collect();
        let result = shrink_sequence_ddmin(&schedule, |subset| {
            let has_3 = subset.iter().any(|s| s == "fault-3");
            let has_11 = subset.iter().any(|s| s == "fault-11");
            if has_3 && has_11 {
                bail!("channel commitment divergence on 0x1122334455667788");
            }
            if subset.len() == 1 {
                bail!("honesty telemetry gate failed: vacuous_faults=[fault-0]");
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(result.minimal, vec!["fault-3", "fault-11"]);
        assert!(result.error.contains("channel commitment divergence"));
        assert!(
            result.attempts < 40,
            "ddmin should shrink 16 items to 2 in O(log n) probes, took {}",
            result.attempts
        );
    }

    #[test]
    fn shrink_uses_root_cause_when_wrapped_with_trace_context() {
        use anyhow::Context;

        // Simulate `run_with_report`'s `.with_context(|| trace.borrow().join("\n"))` wrapper:
        // line 0 varies with `lsp`, `fault_policy`, `payments`, and `phases`, while the root
        // cause identifies the real bug. Shrinker must drop `lsp`, simplify `fault_policy`,
        // minimize `payments`/`phases`, and STILL reject unrelated root causes!
        let shrunk = shrink_with_predicate(
            77,
            64,
            4,
            RandomFaultPolicy::Continuous,
            true,
            |payments, phases, policy, lsp| {
                let trace_header = format!(
                    "driver +00000ms fiber=test seed=77 scenario=Random {{ payments: {payments}, phases: {phases}, fault_policy: {policy:?}, lsp: {lsp} }}\nhost +00000ms A start 1"
                );
                if payments < 6 {
                    return Err(anyhow::anyhow!(
                        "honesty telemetry gate failed: vacuous_faults=[chaos:crash]"
                    ))
                    .with_context(|| trace_header);
                }
                if payments >= 10 && phases >= 2 {
                    return Err(anyhow::anyhow!(
                        "conservation violation: channel 0xdeadbeef balance mismatch"
                    ))
                    .with_context(|| trace_header);
                }
                Ok(())
            },
        )
        .unwrap();
        assert!(
            !shrunk.lsp,
            "must drop LSP when root cause reproduces without LSP"
        );
        assert_eq!(shrunk.fault_policy, RandomFaultPolicy::Windows);
        assert_eq!(shrunk.payments, 10);
        assert_eq!(shrunk.phases, 2);
        assert!(shrunk.error.contains("conservation violation"));
    }

    #[test]
    fn shrink_binary_searches_to_minimal_reproducer() {
        // Synthetic bug triggers only when payments >= 13, phases >= 3, and fault_policy != Windows.
        let shrunk = shrink_with_predicate(
            999,
            128,
            8,
            RandomFaultPolicy::Continuous,
            true,
            |payments, phases, policy, _lsp| {
                if payments >= 13 && phases >= 3 && policy != RandomFaultPolicy::Windows {
                    bail!("synthetic bug triggered");
                }
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(shrunk.payments, 13);
        assert_eq!(shrunk.phases, 3);
        assert_eq!(shrunk.fault_policy, RandomFaultPolicy::Payments);
        assert!(!shrunk.lsp);
        assert_eq!(
            shrunk.cli_command(),
            "fiber-dst random 999 --payments 13 --phases 3 --chaos-payments --no-lsp"
        );
    }

    #[test]
    fn shrink_rejects_unrelated_error_signature_drift() {
        let shrunk = shrink_with_predicate(
            77,
            32,
            4,
            RandomFaultPolicy::Continuous,
            true,
            |payments, _phases, _policy, _lsp| {
                if payments >= 10 {
                    bail!("balance conservation mismatch on 0xdeadbeef12345678");
                }
                bail!("honesty telemetry gate failed: vacuous_faults=[pause:ForwardFulfill(armed=1, fired=0)]");
            },
        )
        .unwrap();
        assert_eq!(shrunk.payments, 10);
        assert!(shrunk.error.contains("balance conservation mismatch"));
    }

    #[test]
    fn corpus_parses_checked_in_regressions_file() {
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("corpus/regressions.corpus");
        let text = std::fs::read_to_string(&path).expect("corpus/regressions.corpus must exist");
        let entries = parse_corpus(&text).expect("corpus/regressions.corpus must parse cleanly");
        assert!(entries.len() >= 10, "expected >= 10 regression corpus rows");
        assert!(entries.iter().any(|e| e.is_fixture));
        assert!(entries.iter().any(|e| !e.is_fixture));
    }

    #[test]
    fn shrink_galloping_search_avoids_large_probes_for_small_minimal_reproducer() {
        let mut simulated_payments = Vec::new();
        let shrunk = shrink_with_predicate(
            7,
            128,
            8,
            RandomFaultPolicy::Windows,
            false,
            |payments, _phases, _policy, _lsp| {
                simulated_payments.push(payments);
                if payments >= 1 {
                    bail!("bug triggers on first payment");
                }
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(shrunk.payments, 1);
        assert_eq!(shrunk.phases, 1);
        // Only the initial 128-payment run plus the single 1-payment probe (no 64/32/16/8/4/2).
        assert_eq!(simulated_payments, vec![128, 1]);
        assert_eq!(shrunk.attempts, 2);
    }
}
