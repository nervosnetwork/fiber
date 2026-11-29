//! Deterministic random-seed shrinker and regression corpus loader for `fiber-dst`.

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

/// Binary-search smaller `(payments, phases, fault_policy, lsp)` parameters for a failing random
/// seed using `predicate` (which returns `Err(msg)` on failure and `Ok(())` on pass).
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
        Err(err) => err.to_string(),
    };

    let mut best_payments = initial_payments;
    let mut best_phases = initial_phases;
    let mut best_policy = initial_policy;
    let mut best_lsp = initial_lsp;
    let mut best_err = initial_err;

    // 1. Try disabling LSP if currently enabled.
    if best_lsp {
        attempts += 1;
        if let Err(err) = predicate(best_payments, best_phases, best_policy, false) {
            best_lsp = false;
            best_err = err.to_string();
        }
    }

    // 2. Try simpler fault policies (`Windows` < `Payments` < `Continuous`).
    let simpler_policies: &[RandomFaultPolicy] = match best_policy {
        RandomFaultPolicy::Continuous => &[RandomFaultPolicy::Windows, RandomFaultPolicy::Payments],
        RandomFaultPolicy::Payments => &[RandomFaultPolicy::Windows],
        RandomFaultPolicy::Windows => &[],
    };
    for &candidate_policy in simpler_policies {
        attempts += 1;
        if let Err(err) = predicate(best_payments, best_phases, candidate_policy, best_lsp) {
            best_policy = candidate_policy;
            best_err = err.to_string();
            break;
        }
    }

    // 3. Binary-search minimum `payments` in `[1, best_payments]`.
    let mut lo = 1usize;
    let mut hi = best_payments;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let cand_phases = best_phases.min(mid);
        attempts += 1;
        match predicate(mid, cand_phases, best_policy, best_lsp) {
            Err(err) => {
                best_payments = mid;
                best_phases = cand_phases;
                best_err = err.to_string();
                hi = mid;
            }
            Ok(()) => {
                lo = mid + 1;
            }
        }
    }

    // 4. Binary-search minimum `phases` in `[1, best_phases]`.
    let mut p_lo = 1usize;
    let mut p_hi = best_phases;
    while p_lo < p_hi {
        let mid = p_lo + (p_hi - p_lo) / 2;
        attempts += 1;
        match predicate(best_payments, mid, best_policy, best_lsp) {
            Err(err) => {
                best_phases = mid;
                best_err = err.to_string();
                p_hi = mid;
            }
            Ok(()) => {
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

/// Shrink a failing `Scenario::Random` seed directly against the real simulation runner.
pub fn shrink_random_seed(
    seed: u64,
    payments: usize,
    phases: usize,
    fault_policy: RandomFaultPolicy,
    lsp: bool,
) -> Result<ShrinkResult> {
    shrink_with_predicate(
        seed,
        payments,
        phases,
        fault_policy,
        lsp,
        |p, ph, pol, has_lsp| {
            let out = run_with_report(
                Scenario::Random {
                    payments: p,
                    phases: ph,
                    fault_policy: pol,
                    lsp: has_lsp,
                },
                seed,
            )?;
            out.report.assert_coverage()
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
        "lsp-rpc-buffer-dos" => Scenario::LspRpcAndBufferDos,
        "byzantine-stale-tamper" => Scenario::ByzantineStaleAndTamper,
        "adversarial-exhaustion-races" => Scenario::AdversarialExhaustionAndRaces,
        "lsp-adversarial-exhaustion" => Scenario::LspAdversarialExhaustion,
        "protocol-state-machine-fuzz" => Scenario::ProtocolStateMachineFuzz,
        "subsystem-suite" => Scenario::SubsystemSuite,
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

    use super::{parse_corpus, shrink_with_predicate};
    use crate::RandomFaultPolicy;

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
    fn corpus_parses_checked_in_regressions_file() {
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("corpus/regressions.corpus");
        let text = std::fs::read_to_string(&path).expect("corpus/regressions.corpus must exist");
        let entries = parse_corpus(&text).expect("corpus/regressions.corpus must parse cleanly");
        assert!(entries.len() >= 10, "expected >= 10 regression corpus rows");
        assert!(entries.iter().any(|e| e.is_fixture));
        assert!(entries.iter().any(|e| !e.is_fixture));
    }
}
