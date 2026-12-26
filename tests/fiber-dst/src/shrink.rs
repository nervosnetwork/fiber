//! Deterministic random-seed shrinker and regression corpus loader for `fiber-dst`.

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;

use anyhow::{bail, ensure, Context, Result};

use crate::{run_with_report, RandomFaultPolicy, Scenario};

/// Optional event-level subset filter used by `ddmin` shrinking and `--only-payments` /
/// `--only-faults` CLI flags to isolate minimal failing payment orders and fault slots.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScheduleFilter {
    pub allowed_payment_indices: Option<BTreeSet<usize>>,
    pub allowed_fault_indices: Option<BTreeSet<usize>>,
}

#[derive(Default)]
struct ScheduleFilterState {
    filter: Option<ScheduleFilter>,
    fault_events_seen: usize,
}

thread_local! {
    static SCHEDULE_FILTER: RefCell<ScheduleFilterState> = RefCell::default();
}

/// Run `f` under an active [`ScheduleFilter`], returning both `f`'s result and the number of
/// fault injection slots encountered during the run.
pub fn with_schedule_filter<R>(
    filter: Option<ScheduleFilter>,
    f: impl FnOnce() -> R,
) -> (R, usize) {
    struct Guard(ScheduleFilterState);
    impl Drop for Guard {
        fn drop(&mut self) {
            SCHEDULE_FILTER.with(|slot| *slot.borrow_mut() = std::mem::take(&mut self.0));
        }
    }
    let prev = SCHEDULE_FILTER.with(|slot| {
        std::mem::replace(
            &mut *slot.borrow_mut(),
            ScheduleFilterState {
                filter,
                fault_events_seen: 0,
            },
        )
    });
    let _guard = Guard(prev);
    let result = f();
    let seen = SCHEDULE_FILTER.with(|slot| slot.borrow().fault_events_seen);
    (result, seen)
}

/// Filter a payment order sequence against the active [`ScheduleFilter::allowed_payment_indices`].
pub(crate) fn filter_payment_orders<T>(orders: impl IntoIterator<Item = T>) -> Vec<T> {
    let orders: Vec<T> = orders.into_iter().collect();
    SCHEDULE_FILTER.with(|slot| {
        let state = slot.borrow();
        let Some(allowed) = state
            .filter
            .as_ref()
            .and_then(|f| f.allowed_payment_indices.as_ref())
        else {
            return orders;
        };
        orders
            .into_iter()
            .enumerate()
            .filter_map(|(idx, order)| allowed.contains(&idx).then_some(order))
            .collect()
    })
}

/// Record one fault-window slot and return whether it is allowed to fire under the active
/// [`ScheduleFilter::allowed_fault_indices`].
pub(crate) fn next_fault_event_allowed() -> bool {
    SCHEDULE_FILTER.with(|slot| {
        let mut state = slot.borrow_mut();
        let idx = state.fault_events_seen;
        state.fault_events_seen = state.fault_events_seen.saturating_add(1);
        state
            .filter
            .as_ref()
            .and_then(|f| f.allowed_fault_indices.as_ref())
            .is_none_or(|allowed| allowed.contains(&idx))
    })
}

/// Return `true` when an active [`ScheduleFilter`] restricts payment or fault indices
/// (e.g., during `ddmin` shrinking or `--only-payments` / `--only-faults` replays).
pub(crate) fn is_filtered() -> bool {
    SCHEDULE_FILTER.with(|slot| {
        slot.borrow().filter.as_ref().is_some_and(|f| {
            f.allowed_payment_indices.is_some() || f.allowed_fault_indices.is_some()
        })
    })
}

/// Event-level `ddmin` shrink result minimizing both coarse parameters and exact payment/fault
/// index subsets while preserving the original failure signature.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DdminShrinkResult {
    pub base: ShrinkResult,
    pub payment_indices: Vec<usize>,
    pub fault_indices: Vec<usize>,
    pub ddmin_attempts: usize,
}

impl DdminShrinkResult {
    /// Emit a copy-pasteable `fiber-dst random ...` reproduction command including any
    /// narrowed `--only-payments` / `--only-faults` subsets.
    pub fn cli_command(&self) -> String {
        let mut cmd = self.base.cli_command();
        if !self.payment_indices.is_empty() && self.payment_indices.len() < self.base.payments {
            let csv = self
                .payment_indices
                .iter()
                .map(usize::to_string)
                .collect::<Vec<_>>()
                .join(",");
            cmd.push_str(&format!(" --only-payments {csv}"));
        }
        if !self.fault_indices.is_empty() {
            let csv = self
                .fault_indices
                .iter()
                .map(usize::to_string)
                .collect::<Vec<_>>()
                .join(",");
            cmd.push_str(&format!(" --only-faults {csv}"));
        }
        cmd
    }
}

/// Run coarse parameter shrinking followed by event-level Zeller `ddmin` over payment order
/// indices and fault-window slots.
pub fn shrink_random_seed_ddmin(
    seed: u64,
    initial_payments: usize,
    initial_phases: usize,
    initial_policy: RandomFaultPolicy,
    initial_lsp: bool,
) -> Result<DdminShrinkResult> {
    let base = shrink_random_seed(
        seed,
        initial_payments,
        initial_phases,
        initial_policy,
        initial_lsp,
    )?;
    let scenario = Scenario::Random {
        payments: base.payments,
        phases: base.phases,
        fault_policy: base.fault_policy,
        lsp: base.lsp,
    };
    let mut ddmin_attempts = 0usize;

    // 1. Shrink payment order indices via ddmin.
    let all_payments: Vec<usize> = (0..base.payments).collect();
    let payment_indices = if all_payments.len() >= 2 {
        match shrink_sequence_ddmin(&all_payments, |subset| {
            let filter = ScheduleFilter {
                allowed_payment_indices: Some(subset.iter().copied().collect()),
                allowed_fault_indices: None,
            };
            let (res, _) = with_schedule_filter(Some(filter), || run_with_report(scenario, seed));
            res.map(|_| ())
        }) {
            Ok(dd) => {
                ddmin_attempts += dd.attempts;
                dd.minimal
            }
            Err(_) => all_payments,
        }
    } else {
        all_payments
    };

    // 2. Measure fault-window count under the shrunk payment set, then ddmin fault slots.
    let payment_filter: BTreeSet<usize> = payment_indices.iter().copied().collect();
    let (_, fault_count) = with_schedule_filter(
        Some(ScheduleFilter {
            allowed_payment_indices: Some(payment_filter.clone()),
            allowed_fault_indices: None,
        }),
        || run_with_report(scenario, seed),
    );
    let fault_indices = if fault_count >= 2 {
        let all_faults: Vec<usize> = (0..fault_count).collect();
        match shrink_sequence_ddmin(&all_faults, |subset| {
            let filter = ScheduleFilter {
                allowed_payment_indices: Some(payment_filter.clone()),
                allowed_fault_indices: Some(subset.iter().copied().collect()),
            };
            let (res, _) = with_schedule_filter(Some(filter), || run_with_report(scenario, seed));
            res.map(|_| ())
        }) {
            Ok(dd) => {
                ddmin_attempts += dd.attempts;
                dd.minimal
            }
            Err(_) => Vec::new(),
        }
    } else {
        Vec::new()
    };

    Ok(DdminShrinkResult {
        base,
        payment_indices,
        fault_indices,
        ddmin_attempts,
    })
}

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
    pub pending_pr: Option<String>,
    pub note: String,
}

fn extract_pending_pr(note: &str) -> Option<String> {
    for token in note.split_whitespace() {
        let trimmed = token.trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']' | ',' | ';'));
        if let Some(id) = trimmed.strip_prefix("pending-pr:") {
            if !id.is_empty() {
                return Some(id.to_owned());
            }
        }
    }
    None
}

/// Resolve a named DST fixture string (matching `tests/replay.rs`) into a [`Scenario`].
/// Parse a fixture scenario name into a [`Scenario`] via the canonical [`crate::SCENARIO_SPECS`]
/// registry.
pub fn parse_fixture_scenario(name: &str) -> Result<Scenario> {
    crate::find_scenario_spec(name)
        .map(|spec| spec.scenario)
        .ok_or_else(|| anyhow::anyhow!("unknown corpus fixture scenario: {name}"))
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
                let pending_pr = extract_pending_pr(&note);
                entries.push(CorpusEntry {
                    label: format!("fixture {name} {seed}"),
                    scenario,
                    seed,
                    is_fixture: true,
                    pending_pr,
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
                let pending_pr = extract_pending_pr(&note);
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
                    pending_pr,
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

    #[test]
    fn schedule_filter_scopes_payment_and_fault_subsets_cleanly() {
        use super::{
            filter_payment_orders, next_fault_event_allowed, with_schedule_filter, ScheduleFilter,
        };

        let filter = ScheduleFilter {
            allowed_payment_indices: Some([1, 3].into_iter().collect()),
            allowed_fault_indices: Some([0, 2].into_iter().collect()),
        };
        let ((filtered, flags), seen) = with_schedule_filter(Some(filter), || {
            let orders = filter_payment_orders(vec!["p0", "p1", "p2", "p3", "p4"]);
            let flags = (0..4)
                .map(|_| next_fault_event_allowed())
                .collect::<Vec<_>>();
            (orders, flags)
        });
        assert_eq!(filtered, vec!["p1", "p3"]);
        assert_eq!(flags, vec![true, false, true, false]);
        assert_eq!(seen, 4);
        // Outside scope, filter is cleared cleanly.
        assert_eq!(filter_payment_orders(vec![10, 20]), vec![10, 20]);
        assert!(next_fault_event_allowed());
    }

    #[test]
    fn coverage_guided_profile_biases_toward_zero_hit_probe_families() {
        use crate::{with_fault_profile_override, FaultProfile};

        assert_eq!(
            FaultProfile::choose_coverage_guided(42, &["watchtower_breach_probe".to_owned()]),
            FaultProfile::WatchtowerHostile
        );
        assert_eq!(
            FaultProfile::choose_coverage_guided(42, &["ckb_chain_reorg_probe".to_owned()]),
            FaultProfile::ChainReorgStress
        );
        assert_eq!(
            FaultProfile::choose_coverage_guided(42, &["pause:ForwardFulfill".to_owned()]),
            FaultProfile::RelayCrashStorm
        );
        with_fault_profile_override(Some(FaultProfile::WatchtowerHostile), || {
            assert_eq!(FaultProfile::from_seed(1), FaultProfile::WatchtowerHostile);
            assert_eq!(
                FaultProfile::from_seed(999),
                FaultProfile::WatchtowerHostile
            );
        });
    }

    #[test]
    fn corpus_parses_pending_pr_tag_for_unmerged_fix_entries() {
        let text = "\
            random 4 --payments 16 --phases 3 --chaos # pending-pr:fix/watchtower-prefix-spam wait for merge\n\
            fixture multihop 42 # already merged\n";
        let entries = parse_corpus(text).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(
            entries[0].pending_pr.as_deref(),
            Some("fix/watchtower-prefix-spam")
        );
        assert_eq!(entries[1].pending_pr, None);
    }
}
