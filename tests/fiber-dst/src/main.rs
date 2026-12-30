#[cfg(not(target_arch = "wasm32"))]
fn main() -> anyhow::Result<()> {
    use anyhow::{bail, Context};
    use fiber_dst::fuzz::{steps_per_sec, FuzzRunner};
    use fiber_dst::{
        format_corpus_entry, load_corpus, parse_corpus, parse_fixture_scenario, parse_seed_or_sha,
        run_canary_suite, run_coverage_fixture, run_with_report, shrink_random_seed,
        shrink_random_seed_ddmin, with_fault_profile_override, with_probe_budget,
        with_schedule_filter, with_trace_mode, DerivedRandomConfig, FailureFingerprint,
        FaultProfile, ProbeBudget, ProbeBudgetScheduler, RandomFaultPolicy, Scenario,
        ScheduleFilter, TraceMode, TAIL_PROBE_SCHEDULED_PREFIX,
    };
    use std::collections::{BTreeMap, BTreeSet};
    use std::io::Write as _;
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    const USAGE: &str = "\
usage:
  fiber-dst random [seed|sha] [--payments N] [--phases N] [--chaos | --chaos-payments] [--no-lsp] [--fault-profile P] [--probe-budget fast|full] [--only-payments CSV] [--only-faults CSV] [--trace full|short|digest] [--report-json PATH] [--assert-coverage]
  fiber-dst fixture <name> [seed|sha] [--trace full|short|digest] [--report-json PATH] [--assert-coverage]
  fiber-dst shrink <seed|sha> [--payments N] [--phases N] [--chaos | --chaos-payments] [--no-lsp] [--fault-profile P] [--ddmin]
  fiber-dst sweep <runs> [start-seed|sha] [--payments N] [--phases N] [--chaos | --chaos-payments] [--no-lsp] [--fault-profile P] [--probe-budget fast|full] [--guided] [--max-seconds N] [--trace full|short|digest] [--metrics-ndjson PATH] [--assert-coverage]
  fiber-dst promote <seed|sha> --note TEXT [--payments N] [--phases N] [--chaos | --chaos-payments] [--no-lsp] [--fault-profile P] [--no-shrink] [--corpus PATH]
  fiber-dst corpus [PATH] [--fixtures-only] [--skip-pending] [--probe-budget fast|full] [--trace full|short|digest] [--assert-coverage]
  fiber-dst canary
  fiber-dst fuzz <name> [seed|sha] [--steps N] [--verify-determinism]
  fiber-dst fuzz smoke [seed|sha]
  fiber-dst fuzz list";

    fn parse_csv_indices(raw: &str) -> anyhow::Result<BTreeSet<usize>> {
        let mut set = BTreeSet::new();
        for part in raw.split(',').filter(|s| !s.trim().is_empty()) {
            set.insert(
                part.trim()
                    .parse::<usize>()
                    .with_context(|| format!("invalid index {part} in {raw}"))?,
            );
        }
        Ok(set)
    }

    let mut args = std::env::args().skip(1);
    let subcommand = match args.next().as_deref() {
        Some("random") => "random",
        Some("fixture") => "fixture",
        Some("shrink") => "shrink",
        Some("sweep") => "sweep",
        Some("promote") => "promote",
        Some("corpus") => "corpus",
        Some("canary") => "canary",
        Some("fuzz") => "fuzz",
        Some("--help" | "-h") => {
            println!("{USAGE}");
            return Ok(());
        }
        _ => bail!("{USAGE}"),
    };

    if subcommand == "canary" {
        if let Some(arg) = args.next() {
            match arg.as_str() {
                "--help" | "-h" => {
                    println!("{USAGE}");
                    return Ok(());
                }
                _ => bail!("unexpected argument {arg}\n{USAGE}"),
            }
        }
        run_canary_suite()?;
        return Ok(());
    }

    if subcommand == "fuzz" {
        let target = match args.next() {
            Some(arg) if arg == "--help" || arg == "-h" => {
                println!("{USAGE}");
                return Ok(());
            }
            Some(arg) => arg,
            None => bail!("fuzz requires <name>, `smoke`, or `list`\n{USAGE}"),
        };

        if target == "list" {
            if let Some(arg) = args.next() {
                match arg.as_str() {
                    "--help" | "-h" => {
                        println!("{USAGE}");
                        return Ok(());
                    }
                    _ => bail!("unexpected argument {arg}\n{USAGE}"),
                }
            }
            let fuzzers = FuzzRunner::registered_fuzzers();
            if fuzzers.is_empty() {
                println!("(no fuzzers registered)");
            } else {
                println!("{:<24} {:>12}  DESCRIPTION", "FUZZER", "SMOKE_STEPS");
                for fuzzer in fuzzers {
                    println!(
                        "{:<24} {:>12}  {}",
                        fuzzer.name(),
                        fuzzer.default_smoke_steps(),
                        fuzzer.description()
                    );
                }
            }
            return Ok(());
        }

        if target == "smoke" {
            let mut seed: Option<u64> = None;
            for arg in args {
                match arg.as_str() {
                    "--help" | "-h" => {
                        println!("{USAGE}");
                        return Ok(());
                    }
                    _ if !arg.starts_with('-') && seed.is_none() => {
                        seed = Some(parse_seed_or_sha(&arg)?);
                    }
                    _ => bail!("unexpected argument {arg}\n{USAGE}"),
                }
            }
            let seed = seed.unwrap_or(42);
            FuzzRunner::run_smoke(seed)?;
            return Ok(());
        }

        let mut seed: Option<u64> = None;
        let mut steps: Option<usize> = None;
        let mut verify_determinism = false;
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--steps" => {
                    steps = Some(
                        args.next()
                            .context("provide a value for --steps")?
                            .parse::<usize>()
                            .context("invalid value for --steps")?,
                    );
                }
                "--verify-determinism" => {
                    verify_determinism = true;
                }
                "--help" | "-h" => {
                    println!("{USAGE}");
                    return Ok(());
                }
                _ if !arg.starts_with('-') && seed.is_none() => {
                    seed = Some(parse_seed_or_sha(&arg)?);
                }
                _ => bail!("unexpected argument {arg}\n{USAGE}"),
            }
        }

        let fuzzer = match FuzzRunner::find_fuzzer(&target) {
            Some(f) => f,
            None => {
                let available: Vec<&'static str> = FuzzRunner::registered_fuzzers()
                    .into_iter()
                    .map(|f| f.name())
                    .collect();
                bail!(
                    "unknown fuzzer '{target}' (registered: {})",
                    if available.is_empty() {
                        "none".to_owned()
                    } else {
                        available.join(", ")
                    }
                );
            }
        };

        let seed = seed.unwrap_or(42);
        let steps = steps.unwrap_or_else(|| fuzzer.default_smoke_steps());
        let start = Instant::now();
        let report = if verify_determinism {
            FuzzRunner::verify_determinism_3x(fuzzer.as_ref(), seed, steps)?
        } else {
            FuzzRunner::run_one(fuzzer.as_ref(), seed, steps)?
        };
        let elapsed = start.elapsed();
        let total_steps = if verify_determinism {
            report.steps.saturating_mul(3)
        } else {
            report.steps
        };
        let throughput = steps_per_sec(total_steps, elapsed.as_secs_f64());
        let det_tag = if verify_determinism {
            " determinism=3x-verified"
        } else {
            ""
        };
        println!(
            "PASS fuzzer={} seed={} steps={} elapsed_ms={} throughput={:.1} steps/s invariants={} state_digest={}{det_tag}",
            report.fuzzer,
            report.seed,
            report.steps,
            elapsed.as_millis(),
            throughput,
            report.invariants_checked,
            report.state_digest,
        );
        return Ok(());
    }

    if subcommand == "fixture" {
        let name = args.next().context("fixture requires a scenario <name>")?;
        let mut seed: Option<u64> = None;
        let mut report_json: Option<PathBuf> = None;
        let mut assert_coverage = false;
        let mut trace_mode = TraceMode::Full;
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--report-json" => {
                    report_json = Some(PathBuf::from(
                        args.next().context("provide a path for --report-json")?,
                    ));
                }
                "--trace" => {
                    let raw = args.next().context("provide a mode for --trace")?;
                    trace_mode = TraceMode::parse(&raw)?;
                }
                "--assert-coverage" => {
                    assert_coverage = true;
                }
                "--help" | "-h" => {
                    println!("{USAGE}");
                    return Ok(());
                }
                _ if !arg.starts_with('-') && seed.is_none() => {
                    seed = Some(parse_seed_or_sha(&arg)?);
                }
                _ => bail!("unexpected argument {arg}\n{USAGE}"),
            }
        }
        let seed = seed.unwrap_or(42);
        let output = with_trace_mode(trace_mode, || match run_coverage_fixture(&name, seed)? {
            Some(output) => Ok(output),
            None => run_with_report(parse_fixture_scenario(&name)?, seed),
        })?;
        if trace_mode != TraceMode::Digest {
            for event in &output.trace {
                println!("{event}");
            }
        }
        if let Some(path) = report_json {
            if let Some(parent) = path.parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent)
                        .with_context(|| format!("create report dir {}", parent.display()))?;
                }
            }
            std::fs::write(&path, serde_json::to_string_pretty(&output.report)?)
                .with_context(|| format!("write report JSON {}", path.display()))?;
        }
        if assert_coverage {
            output.report.assert_coverage()?;
        }
        return Ok(());
    }

    if subcommand == "corpus" {
        let mut path: Option<PathBuf> = None;
        let mut fixtures_only = false;
        let mut skip_pending = false;
        let mut assert_coverage = false;
        let mut probe_budget = ProbeBudget::Full;
        let mut trace_mode = TraceMode::Digest;
        let mut jobs: usize = 1;
        let mut only_index: Option<usize> = None;
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--fixtures-only" => fixtures_only = true,
                "--skip-pending" => skip_pending = true,
                "--assert-coverage" => assert_coverage = true,
                "--probe-budget" => {
                    let raw = args.next().context("provide a mode for --probe-budget")?;
                    probe_budget = ProbeBudget::parse(&raw)?;
                }
                "--trace" => {
                    let raw = args.next().context("provide a mode for --trace")?;
                    trace_mode = TraceMode::parse(&raw)?;
                }
                "-j" | "--jobs" => {
                    jobs = args
                        .next()
                        .context("provide a value for --jobs")?
                        .parse::<usize>()
                        .context("invalid value for --jobs")?
                        .max(1);
                }
                "--only-index" => {
                    only_index = Some(
                        args.next()
                            .context("provide a value for --only-index")?
                            .parse::<usize>()
                            .context("invalid value for --only-index")?,
                    );
                }
                "--help" | "-h" => {
                    println!("{USAGE}");
                    return Ok(());
                }
                _ if !arg.starts_with('-') && path.is_none() => {
                    path = Some(PathBuf::from(arg));
                }
                _ => bail!("unexpected argument {arg}\n{USAGE}"),
            }
        }
        let corpus_path = path.unwrap_or_else(|| {
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("corpus/regressions.corpus")
        });
        let entries = load_corpus(&corpus_path)?;
        let selected: Vec<_> = entries
            .into_iter()
            .filter(|entry| !fixtures_only || entry.is_fixture)
            .collect();
        if let Some(idx) = only_index {
            let entry = selected
                .get(idx)
                .with_context(|| format!("corpus index {idx} out of range"))?;
            let output = with_probe_budget(probe_budget, || {
                with_trace_mode(trace_mode, || {
                    with_fault_profile_override(entry.fault_profile, || {
                        run_with_report(entry.scenario, entry.seed)
                    })
                })
            })
            .with_context(|| format!("corpus entry failed: {}", entry.label))?;
            if assert_coverage {
                output
                    .report
                    .assert_coverage()
                    .with_context(|| format!("corpus coverage gate failed: {}", entry.label))?;
            }
            println!(
                "PASS {} trace_digest={} state_digest={}",
                entry.label, output.report.trace_digest, output.report.state_digest
            );
            return Ok(());
        }
        eprintln!(
            "fiber-dst corpus: running {} entries from {} (trace={}, jobs={jobs})",
            selected.len(),
            corpus_path.display(),
            trace_mode.as_str()
        );
        if jobs > 1 {
            use std::sync::atomic::{AtomicUsize, Ordering};
            use std::sync::Mutex;

            let exe = std::env::current_exe().context("resolve current executable")?;
            let mut work: Vec<usize> = Vec::new();
            for (idx, entry) in selected.iter().enumerate() {
                if skip_pending {
                    if let Some(pr) = &entry.pending_pr {
                        println!("SKIP {} (pending-pr:{pr})", entry.label);
                        continue;
                    }
                }
                work.push(idx);
            }
            // LPT heuristic: schedule heavy random/high-density entries first to minimize tail.
            work.sort_by_key(|&idx| {
                let e = &selected[idx];
                let weight: usize = if !e.is_fixture {
                    if e.label.contains("--payments 128") {
                        1000
                    } else if e.label.contains("--chaos") {
                        500
                    } else {
                        200
                    }
                } else if e.label.contains("extreme-high-density") {
                    800
                } else {
                    10
                };
                std::cmp::Reverse(weight)
            });
            let next_pos = AtomicUsize::new(0);
            let failures: Mutex<Vec<(usize, String, String)>> = Mutex::new(Vec::new());
            let worker_count = jobs.min(work.len().max(1));
            std::thread::scope(|s| {
                for _ in 0..worker_count {
                    s.spawn(|| loop {
                        let pos = next_pos.fetch_add(1, Ordering::Relaxed);
                        let Some(&idx) = work.get(pos) else {
                            break;
                        };
                        let entry = &selected[idx];
                        let mut cmd = std::process::Command::new(&exe);
                        cmd.arg("corpus")
                            .arg(&corpus_path)
                            .arg("--only-index")
                            .arg(idx.to_string())
                            .arg("--probe-budget")
                            .arg(probe_budget.cli_value())
                            .arg("--trace")
                            .arg(trace_mode.as_str());
                        if fixtures_only {
                            cmd.arg("--fixtures-only");
                        }
                        if assert_coverage {
                            cmd.arg("--assert-coverage");
                        }
                        match cmd.output() {
                            Ok(out) if out.status.success() => {
                                let stdout = String::from_utf8_lossy(&out.stdout);
                                for line in stdout.lines() {
                                    if line.starts_with("PASS ") {
                                        println!("{line}");
                                    }
                                }
                            }
                            Ok(out) => {
                                let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
                                let tail: String = stderr
                                    .lines()
                                    .rev()
                                    .take(12)
                                    .collect::<Vec<_>>()
                                    .into_iter()
                                    .rev()
                                    .collect::<Vec<_>>()
                                    .join("\n");
                                eprintln!("FAIL {}:\n{tail}", entry.label);
                                failures
                                    .lock()
                                    .unwrap()
                                    .push((idx, entry.label.clone(), tail));
                            }
                            Err(err) => {
                                eprintln!("FAIL {} (spawn): {err}", entry.label);
                                failures.lock().unwrap().push((
                                    idx,
                                    entry.label.clone(),
                                    err.to_string(),
                                ));
                            }
                        }
                    });
                }
            });
            let failed = failures.into_inner().unwrap();
            if !failed.is_empty() {
                bail!(
                    "corpus finished with {} failing entry(ies); first: {}",
                    failed.len(),
                    failed[0].1
                );
            }
            return Ok(());
        }
        for entry in selected {
            if skip_pending {
                if let Some(pr) = &entry.pending_pr {
                    println!("SKIP {} (pending-pr:{pr})", entry.label);
                    continue;
                }
            }
            eprintln!("  replaying {} ({})", entry.label, entry.note);
            let output = with_probe_budget(probe_budget, || {
                with_trace_mode(trace_mode, || {
                    with_fault_profile_override(entry.fault_profile, || {
                        run_with_report(entry.scenario, entry.seed)
                    })
                })
            })
            .with_context(|| format!("corpus entry failed: {}", entry.label))?;
            if assert_coverage {
                output
                    .report
                    .assert_coverage()
                    .with_context(|| format!("corpus coverage gate failed: {}", entry.label))?;
            }
            println!(
                "PASS {} trace_digest={} state_digest={}",
                entry.label, output.report.trace_digest, output.report.state_digest
            );
        }
        return Ok(());
    }

    let mut seed: Option<u64> = None;
    let mut sweep_runs: Option<usize> = None;
    let mut payments_opt: Option<usize> = None;
    let mut phases_opt: Option<usize> = None;
    let mut fault_policy_opt: Option<RandomFaultPolicy> = None;
    let mut lsp_opt: Option<bool> = None;
    let mut ddmin = false;
    let mut guided = false;
    let mut no_shrink = false;
    let mut max_seconds: Option<u64> = None;
    let mut fault_profile_override: Option<FaultProfile> = None;
    let mut probe_budget_opt: Option<ProbeBudget> = None;
    let mut only_payments: Option<BTreeSet<usize>> = None;
    let mut only_faults: Option<BTreeSet<usize>> = None;
    let mut trace_mode_opt: Option<TraceMode> = None;
    let mut report_json: Option<PathBuf> = None;
    let mut metrics_ndjson: Option<PathBuf> = None;
    let mut corpus_path_opt: Option<PathBuf> = None;
    let mut promote_note: Option<String> = None;
    let mut assert_coverage = false;
    let mut jobs: usize = 1;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-j" | "--jobs" => {
                jobs = args
                    .next()
                    .context("provide a value for --jobs")?
                    .parse::<usize>()
                    .context("invalid value for --jobs")?
                    .max(1);
            }
            "--payments" => {
                payments_opt = Some(
                    args.next()
                        .context("provide a value for --payments")?
                        .parse()
                        .context("invalid value for --payments")?,
                );
            }
            "--phases" => {
                phases_opt = Some(
                    args.next()
                        .context("provide a value for --phases")?
                        .parse()
                        .context("invalid value for --phases")?,
                );
            }
            "--chaos" => {
                fault_policy_opt = Some(RandomFaultPolicy::Continuous);
            }
            "--chaos-payments" => {
                fault_policy_opt = Some(RandomFaultPolicy::Payments);
            }
            "--no-lsp" => {
                lsp_opt = Some(false);
            }
            "--ddmin" => {
                ddmin = true;
            }
            "--guided" => {
                guided = true;
            }
            "--no-shrink" => {
                no_shrink = true;
            }
            "--max-seconds" => {
                max_seconds = Some(
                    args.next()
                        .context("provide a value for --max-seconds")?
                        .parse()
                        .context("invalid value for --max-seconds")?,
                );
            }
            "--fault-profile" => {
                let raw = args.next().context("provide a value for --fault-profile")?;
                fault_profile_override = Some(FaultProfile::parse(&raw)?);
            }
            "--probe-budget" => {
                let raw = args.next().context("provide a value for --probe-budget")?;
                probe_budget_opt = Some(ProbeBudget::parse(&raw)?);
            }
            "--only-payments" => {
                let raw = args
                    .next()
                    .context("provide CSV indices for --only-payments")?;
                only_payments = Some(parse_csv_indices(&raw)?);
            }
            "--only-faults" => {
                let raw = args
                    .next()
                    .context("provide CSV indices for --only-faults")?;
                only_faults = Some(parse_csv_indices(&raw)?);
            }
            "--trace" => {
                let raw = args.next().context("provide a mode for --trace")?;
                trace_mode_opt = Some(TraceMode::parse(&raw)?);
            }
            "--report-json" => {
                report_json = Some(PathBuf::from(
                    args.next().context("provide a path for --report-json")?,
                ));
            }
            "--metrics-ndjson" => {
                metrics_ndjson = Some(PathBuf::from(
                    args.next().context("provide a path for --metrics-ndjson")?,
                ));
            }
            "--corpus" => {
                corpus_path_opt = Some(PathBuf::from(
                    args.next().context("provide a path for --corpus")?,
                ));
            }
            "--note" => {
                promote_note = Some(args.next().context("provide text for --note")?);
            }
            "--assert-coverage" => {
                assert_coverage = true;
            }
            "--help" | "-h" => {
                println!("{USAGE}");
                return Ok(());
            }
            _ if !arg.starts_with('-') && subcommand == "sweep" && sweep_runs.is_none() => {
                sweep_runs = Some(
                    arg.parse::<usize>()
                        .with_context(|| format!("invalid sweep run count {arg}"))?,
                );
            }
            _ if !arg.starts_with('-') && seed.is_none() => {
                seed = Some(parse_seed_or_sha(&arg)?);
            }
            _ => bail!("unexpected argument {arg}\n{USAGE}"),
        }
    }

    let has_explicit_override = payments_opt.is_some()
        || phases_opt.is_some()
        || fault_policy_opt.is_some()
        || lsp_opt.is_some()
        || fault_profile_override.is_some();

    let resolve_params =
        |cur_seed: u64| -> (usize, usize, RandomFaultPolicy, bool, Option<FaultProfile>) {
            if has_explicit_override {
                (
                    payments_opt.unwrap_or(128),
                    phases_opt.unwrap_or(8),
                    fault_policy_opt.unwrap_or(RandomFaultPolicy::Windows),
                    lsp_opt.unwrap_or(true),
                    fault_profile_override,
                )
            } else {
                let derived = DerivedRandomConfig::from_seed(cur_seed);
                (
                    derived.payments,
                    derived.phases,
                    derived.fault_policy,
                    derived.lsp,
                    Some(derived.fault_profile),
                )
            }
        };

    if subcommand == "sweep" {
        let runs = sweep_runs.context("sweep requires <runs>")?;
        if guided && fault_profile_override.is_some() {
            bail!("--guided cannot be combined with an explicit --fault-profile");
        }
        let start_seed = seed.unwrap_or(1);
        let trace_mode = trace_mode_opt.unwrap_or(TraceMode::Digest);
        let probe_budget = probe_budget_opt.unwrap_or_else(ProbeBudget::fast_default);
        let probe_budget_cli = probe_budget.cli_value();
        let deadline = max_seconds.map(|secs| Instant::now() + Duration::from_secs(secs));
        let mut carried_zero_hits: Vec<String> = Vec::new();
        let mut aggregate_zero_hits: Option<BTreeSet<String>> = None;
        let mut scheduled_tail_probes: BTreeSet<String> = BTreeSet::new();
        let mut clusters: BTreeMap<String, (FailureFingerprint, Vec<String>)> = BTreeMap::new();
        let mut passed = 0usize;
        let mut failed = 0usize;
        let mut executed = 0usize;
        let mut ndjson_file = if let Some(path) = &metrics_ndjson {
            if let Some(parent) = path.parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent)?;
                }
            }
            Some(
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(path)
                    .with_context(|| format!("open metrics ndjson {}", path.display()))?,
            )
        } else {
            None
        };

        if jobs > 1 && !guided {
            use std::sync::atomic::{AtomicUsize, Ordering};
            use std::sync::Mutex;

            let exe = std::env::current_exe().context("resolve current executable")?;
            let pid = std::process::id();
            let next_idx = AtomicUsize::new(0);
            struct ParallelSeedResult {
                cur_seed: u64,
                wall_ms: u64,
                profile: FaultProfile,
                payments: usize,
                phases: usize,
                lsp: bool,
                cmd: String,
                outcome: std::result::Result<(String, String, Vec<String>, Vec<String>), String>,
            }
            let results: Mutex<Vec<ParallelSeedResult>> = Mutex::new(Vec::new());
            let worker_count = jobs.min(runs.max(1));
            std::thread::scope(|s| {
                for _ in 0..worker_count {
                    s.spawn(|| loop {
                        if deadline.is_some_and(|d| Instant::now() >= d) {
                            break;
                        }
                        let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                        if idx >= runs {
                            break;
                        }
                        let cur_seed = start_seed.wrapping_add(idx as u64);
                        let (payments, phases, fault_policy, lsp, base_profile) =
                            resolve_params(cur_seed);
                        let chosen_profile =
                            base_profile.unwrap_or_else(|| FaultProfile::from_seed(cur_seed));
                        let policy_flag = match fault_policy {
                            RandomFaultPolicy::Windows => "",
                            RandomFaultPolicy::Continuous => " --chaos",
                            RandomFaultPolicy::Payments => " --chaos-payments",
                        };
                        let lsp_flag = if lsp { "" } else { " --no-lsp" };
                        let cmd_str = format!(
                            "fiber-dst random {cur_seed} --payments {payments} --phases {phases}{policy_flag}{lsp_flag} --fault-profile {} --probe-budget {probe_budget_cli}",
                            chosen_profile.as_str()
                        );
                        let report_path = std::env::temp_dir().join(format!(
                            "fiber-dst-sweep-{pid}-{idx}-{cur_seed}.json"
                        ));
                        let mut cmd = std::process::Command::new(&exe);
                        cmd.arg("random")
                            .arg(cur_seed.to_string())
                            .arg("--payments")
                            .arg(payments.to_string())
                            .arg("--phases")
                            .arg(phases.to_string())
                            .arg("--fault-profile")
                            .arg(chosen_profile.as_str())
                            .arg("--probe-budget")
                            .arg(&probe_budget_cli)
                            .arg("--trace")
                            .arg(trace_mode.as_str())
                            .arg("--report-json")
                            .arg(&report_path);
                        match fault_policy {
                            RandomFaultPolicy::Windows => {}
                            RandomFaultPolicy::Continuous => {
                                cmd.arg("--chaos");
                            }
                            RandomFaultPolicy::Payments => {
                                cmd.arg("--chaos-payments");
                            }
                        }
                        if !lsp {
                            cmd.arg("--no-lsp");
                        }
                        let started = Instant::now();
                        let outcome = match cmd.output() {
                            Ok(out) if out.status.success() => {
                                let parsed = std::fs::read_to_string(&report_path)
                                    .ok()
                                    .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok());
                                let _ = std::fs::remove_file(&report_path);
                                if let Some(val) = parsed {
                                    let td = val["trace_digest"]
                                        .as_str()
                                        .unwrap_or("unknown")
                                        .to_owned();
                                    let sd = val["state_digest"]
                                        .as_str()
                                        .unwrap_or("unknown")
                                        .to_owned();
                                    let zero_hits = val["zero_hit_probes"]
                                        .as_array()
                                        .map(|arr| {
                                            arr.iter()
                                                .filter_map(|v| v.as_str().map(str::to_owned))
                                                .collect::<Vec<_>>()
                                        })
                                        .unwrap_or_default();
                                    let scheduled = val["coverage"]
                                        .as_object()
                                        .map(|m| {
                                            m.iter()
                                                .filter(|(_, v)| v.as_u64().unwrap_or(0) > 0)
                                                .filter_map(|(k, _)| {
                                                    k.strip_prefix(TAIL_PROBE_SCHEDULED_PREFIX)
                                                        .map(str::to_owned)
                                                })
                                                .collect::<Vec<_>>()
                                        })
                                        .unwrap_or_default();
                                    Ok((td, sd, zero_hits, scheduled))
                                } else {
                                    Ok((
                                        "unknown".to_owned(),
                                        "unknown".to_owned(),
                                        Vec::new(),
                                        Vec::new(),
                                    ))
                                }
                            }
                            Ok(out) => {
                                let _ = std::fs::remove_file(&report_path);
                                let stderr = String::from_utf8_lossy(&out.stderr);
                                let root = stderr
                                    .lines()
                                    .rev()
                                    .find(|l| {
                                        let t = l.trim();
                                        !t.is_empty()
                                            && !t.starts_with("note:")
                                            && !t.starts_with("Caused by:")
                                    })
                                    .map(|l| {
                                        let t = l.trim();
                                        t.split_once(": ")
                                            .filter(|(p, _)| {
                                                p.chars().all(|c| c.is_ascii_digit())
                                                    || *p == "Error"
                                            })
                                            .map(|(_, rest)| rest)
                                            .unwrap_or(t)
                                            .to_owned()
                                    })
                                    .unwrap_or_else(|| format!("exit status {}", out.status));
                                Err(root)
                            }
                            Err(err) => {
                                let _ = std::fs::remove_file(&report_path);
                                Err(err.to_string())
                            }
                        };
                        let wall_ms = started.elapsed().as_millis() as u64;
                        match &outcome {
                            Ok((td, sd, zh, _)) => {
                                let td_short = &td[..td.len().min(12)];
                                let sd_short = &sd[..sd.len().min(12)];
                                println!(
                                    "PASS seed={cur_seed} wall_ms={wall_ms} profile={} payments={payments} phases={phases} zero_hits={} trace_digest={td_short} state_digest={sd_short}",
                                    chosen_profile.as_str(),
                                    zh.len()
                                );
                            }
                            Err(root) => {
                                let fp = FailureFingerprint::from_error(root);
                                eprintln!(
                                    "FAIL {cmd_str}\n  wall_ms={wall_ms} fingerprint={} [{}] error: {root}",
                                    fp.hash, fp.category
                                );
                            }
                        }
                        results.lock().unwrap().push(ParallelSeedResult {
                            cur_seed,
                            wall_ms,
                            profile: chosen_profile,
                            payments,
                            phases,
                            lsp,
                            cmd: cmd_str,
                            outcome,
                        });
                    });
                }
            });
            let mut finished = results.into_inner().unwrap();
            finished.sort_by_key(|r| r.cur_seed);
            executed = finished.len();
            for item in finished {
                match item.outcome {
                    Ok((td, sd, zh, sched)) => {
                        passed += 1;
                        scheduled_tail_probes.extend(sched);
                        let cur_zero_set: BTreeSet<String> = zh.iter().cloned().collect();
                        aggregate_zero_hits = Some(match aggregate_zero_hits {
                            Some(prev) => prev.intersection(&cur_zero_set).cloned().collect(),
                            None => cur_zero_set,
                        });
                        if let Some(f) = ndjson_file.as_mut() {
                            let row = serde_json::json!({
                                "seed": item.cur_seed,
                                "status": "PASS",
                                "wall_ms": item.wall_ms,
                                "profile": item.profile.as_str(),
                                "payments": item.payments,
                                "phases": item.phases,
                                "lsp": item.lsp,
                                "zero_hits": zh.len(),
                                "trace_digest": td,
                                "state_digest": sd,
                            });
                            writeln!(f, "{row}")?;
                        }
                    }
                    Err(root) => {
                        failed += 1;
                        let fp = FailureFingerprint::from_error(&root);
                        clusters
                            .entry(fp.hash.clone())
                            .or_insert_with(|| (fp.clone(), Vec::new()))
                            .1
                            .push(item.cmd.clone());
                        if let Some(f) = ndjson_file.as_mut() {
                            let row = serde_json::json!({
                                "seed": item.cur_seed,
                                "status": "FAIL",
                                "wall_ms": item.wall_ms,
                                "profile": item.profile.as_str(),
                                "payments": item.payments,
                                "phases": item.phases,
                                "lsp": item.lsp,
                                "fingerprint": fp,
                                "command": item.cmd,
                                "error": root,
                            });
                            writeln!(f, "{row}")?;
                        }
                    }
                }
            }
        } else {
            for idx in 0..runs {
                if deadline.is_some_and(|d| Instant::now() >= d) {
                    eprintln!(
                        "SWEEP time budget reached ({}s) after {executed}/{runs} seeds",
                        max_seconds.unwrap_or(0)
                    );
                    break;
                }
                executed += 1;
                let cur_seed = start_seed.wrapping_add(idx as u64);
                let (payments, phases, fault_policy, lsp, base_profile) = resolve_params(cur_seed);
                let chosen_profile = if guided {
                    FaultProfile::choose_coverage_guided(cur_seed, &carried_zero_hits)
                } else {
                    base_profile.unwrap_or_else(|| FaultProfile::from_seed(cur_seed))
                };
                let policy_flag = match fault_policy {
                    RandomFaultPolicy::Windows => "",
                    RandomFaultPolicy::Continuous => " --chaos",
                    RandomFaultPolicy::Payments => " --chaos-payments",
                };
                let lsp_flag = if lsp { "" } else { " --no-lsp" };
                let cmd = format!(
                "fiber-dst random {cur_seed} --payments {payments} --phases {phases}{policy_flag}{lsp_flag} --fault-profile {} --probe-budget {probe_budget_cli}",
                chosen_profile.as_str()
            );
                let started = Instant::now();
                let res = with_probe_budget(probe_budget, || {
                    with_trace_mode(trace_mode, || {
                        with_fault_profile_override(Some(chosen_profile), || {
                            run_with_report(
                                Scenario::Random {
                                    payments,
                                    phases,
                                    fault_policy,
                                    lsp,
                                },
                                cur_seed,
                            )
                        })
                    })
                });
                let wall_ms = started.elapsed().as_millis() as u64;
                match res {
                    Ok(output) => {
                        passed += 1;
                        for (k, &count) in &output.report.coverage {
                            if count > 0 {
                                if let Some(name) = k.strip_prefix(TAIL_PROBE_SCHEDULED_PREFIX) {
                                    scheduled_tail_probes.insert(name.to_owned());
                                }
                            }
                        }
                        carried_zero_hits = output
                            .report
                            .zero_hit_probes()
                            .into_iter()
                            .map(str::to_owned)
                            .collect();
                        let cur_zero_set: BTreeSet<String> =
                            carried_zero_hits.iter().cloned().collect();
                        aggregate_zero_hits = Some(match aggregate_zero_hits {
                            Some(prev) => prev.intersection(&cur_zero_set).cloned().collect(),
                            None => cur_zero_set,
                        });
                        println!(
                        "PASS seed={cur_seed} wall_ms={wall_ms} profile={} payments={payments} phases={phases} zero_hits={} trace_digest={} state_digest={}",
                        chosen_profile.as_str(),
                        carried_zero_hits.len(),
                        &output.report.trace_digest[..12],
                        &output.report.state_digest[..12],
                    );
                        if let Some(f) = ndjson_file.as_mut() {
                            let row = serde_json::json!({
                                "seed": cur_seed,
                                "status": "PASS",
                                "wall_ms": wall_ms,
                                "profile": chosen_profile.as_str(),
                                "payments": payments,
                                "phases": phases,
                                "lsp": lsp,
                                "zero_hits": carried_zero_hits.len(),
                                "trace_digest": output.report.trace_digest,
                                "state_digest": output.report.state_digest,
                            });
                            writeln!(f, "{row}")?;
                        }
                    }
                    Err(err) => {
                        failed += 1;
                        let root = err.root_cause().to_string();
                        let fp = FailureFingerprint::from_error(&root);
                        clusters
                            .entry(fp.hash.clone())
                            .or_insert_with(|| (fp.clone(), Vec::new()))
                            .1
                            .push(cmd.clone());
                        eprintln!(
                            "FAIL {cmd}\n  wall_ms={wall_ms} fingerprint={} [{}] error: {root}",
                            fp.hash, fp.category
                        );
                        if let Some(f) = ndjson_file.as_mut() {
                            let row = serde_json::json!({
                                "seed": cur_seed,
                                "status": "FAIL",
                                "wall_ms": wall_ms,
                                "profile": chosen_profile.as_str(),
                                "payments": payments,
                                "phases": phases,
                                "lsp": lsp,
                                "fingerprint": fp,
                                "command": cmd,
                                "error": root,
                            });
                            writeln!(f, "{row}")?;
                        }
                    }
                }
            }
        }
        let aggregate_zero_hits: Vec<String> = aggregate_zero_hits
            .unwrap_or_default()
            .into_iter()
            .collect();
        let unscheduled_tail_keys = match probe_budget {
            ProbeBudget::Full => BTreeSet::new(),
            ProbeBudget::Fast { .. } => {
                ProbeBudgetScheduler::unscheduled_coverage_keys(&scheduled_tail_probes)
            }
        };
        let gated_zero_hits: Vec<&String> = aggregate_zero_hits
            .iter()
            .filter(|key| !unscheduled_tail_keys.contains(key.as_str()))
            .collect();
        println!(
            "SWEEP summary: passed={passed} failed={failed} executed={executed} total={runs} probe_budget={probe_budget_cli} distinct_fingerprints={} aggregate_zero_hits={aggregate_zero_hits:?}",
            clusters.len()
        );
        for (hash, (fp, cmds)) in &clusters {
            eprintln!(
                "  CLUSTER {hash} [{}] count={} sig={} sample={}",
                fp.category,
                cmds.len(),
                fp.signature,
                cmds[0]
            );
        }
        if failed > 0 {
            bail!(
                "sweep finished with {failed} failing seed(s) across {} failure cluster(s)",
                clusters.len()
            );
        }
        if assert_coverage && !gated_zero_hits.is_empty() {
            bail!("sweep aggregate coverage gate failed: zero_hit_probes={gated_zero_hits:?}");
        }
        return Ok(());
    }

    if subcommand == "shrink" {
        let seed = seed.context("shrink requires an explicit <seed|sha>")?;
        let (payments, phases, fault_policy, lsp, profile) = resolve_params(seed);
        let trace_mode = trace_mode_opt.unwrap_or(TraceMode::Digest);
        with_trace_mode(trace_mode, || {
            with_fault_profile_override(profile, || -> anyhow::Result<()> {
                if ddmin {
                    let shrunk =
                        shrink_random_seed_ddmin(seed, payments, phases, fault_policy, lsp)?;
                    let fp = shrunk.base.fingerprint();
                    println!("minimal_command: {}", shrunk.cli_command());
                    println!("fingerprint: {} [{}]", fp.hash, fp.category);
                    println!("attempts: {}", shrunk.base.attempts + shrunk.ddmin_attempts);
                    println!("payment_indices: {:?}", shrunk.payment_indices);
                    println!("fault_indices: {:?}", shrunk.fault_indices);
                    println!("error: {}", shrunk.base.error);
                } else {
                    let shrunk = shrink_random_seed(seed, payments, phases, fault_policy, lsp)?;
                    let fp = shrunk.fingerprint();
                    println!("minimal_command: {}", shrunk.cli_command());
                    println!("fingerprint: {} [{}]", fp.hash, fp.category);
                    println!("attempts: {}", shrunk.attempts);
                    println!("error: {}", shrunk.error);
                }
                Ok(())
            })
        })?;
        return Ok(());
    }

    if subcommand == "promote" {
        let seed = seed.context("promote requires an explicit <seed|sha>")?;
        let note = promote_note.context("promote requires --note TEXT")?;
        let (mut payments, mut phases, mut fault_policy, mut lsp, mut profile) =
            resolve_params(seed);
        let corpus_path = corpus_path_opt.unwrap_or_else(|| {
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("corpus/regressions.corpus")
        });
        let run_once = |p: usize,
                        ph: usize,
                        pol: RandomFaultPolicy,
                        has_lsp: bool,
                        prof: Option<FaultProfile>| {
            with_trace_mode(TraceMode::Digest, || {
                with_fault_profile_override(prof, || {
                    run_with_report(
                        Scenario::Random {
                            payments: p,
                            phases: ph,
                            fault_policy: pol,
                            lsp: has_lsp,
                        },
                        seed,
                    )
                })
            })
        };
        if !no_shrink {
            if let Ok(shrunk) = with_trace_mode(TraceMode::Digest, || {
                with_fault_profile_override(profile, || {
                    shrink_random_seed(seed, payments, phases, fault_policy, lsp)
                })
            }) {
                payments = shrunk.payments;
                phases = shrunk.phases;
                fault_policy = shrunk.fault_policy;
                lsp = shrunk.lsp;
                profile = shrunk.fault_profile;
                eprintln!(
                    "promote: shrunk seed {seed} -> {} (attempts={})",
                    shrunk.cli_command(),
                    shrunk.attempts
                );
            }
        }
        // Verify 2x deterministic replay before appending to the regression corpus.
        let r1 = run_once(payments, phases, fault_policy, lsp, profile);
        let r2 = run_once(payments, phases, fault_policy, lsp, profile);
        match (r1, r2) {
            (Ok(o1), Ok(o2)) => {
                if o1.report.trace_digest != o2.report.trace_digest
                    || o1.report.state_digest != o2.report.state_digest
                {
                    bail!(
                        "promote aborted: seed {seed} is non-deterministic across 2x replay (trace {} vs {}, state {} vs {})",
                        o1.report.trace_digest,
                        o2.report.trace_digest,
                        o1.report.state_digest,
                        o2.report.state_digest,
                    );
                }
            }
            (Err(e1), Err(e2)) => {
                let root1 = e1.root_cause().to_string();
                let root2 = e2.root_cause().to_string();
                let full1 = e1.to_string();
                let full2 = e2.to_string();
                if root1 != root2 || full1 != full2 {
                    bail!(
                        "promote aborted: seed {seed} produced non-deterministic failure across 2x replay ({root1:?} vs {root2:?})"
                    );
                }
            }
            _ => bail!(
                "promote aborted: seed {seed} flaked (passed once, failed once) across 2x replay"
            ),
        }
        let line = format_corpus_entry(seed, payments, phases, fault_policy, lsp, profile, &note);
        let parsed = parse_corpus(&line)
            .with_context(|| format!("promote produced unparseable corpus entry: {line}"))?;
        if parsed.len() != 1 {
            bail!(
                "promote produced invalid corpus entry count: {}",
                parsed.len()
            );
        }
        let needs_leading_newline = match std::fs::read(&corpus_path) {
            Ok(bytes) if !bytes.is_empty() => !bytes.ends_with(b"\n"),
            _ => false,
        };
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&corpus_path)
            .with_context(|| format!("open corpus {}", corpus_path.display()))?;
        if needs_leading_newline {
            writeln!(f)?;
        }
        writeln!(f, "{line}")?;
        println!("PROMOTED -> {}: {line}", corpus_path.display());
        return Ok(());
    }

    let seed = seed.unwrap_or_else(rand::random);
    let (payments, phases, fault_policy, lsp, effective_profile) = resolve_params(seed);
    let trace_mode = trace_mode_opt.unwrap_or(TraceMode::Full);
    let probe_budget = probe_budget_opt.unwrap_or(ProbeBudget::Full);
    if let Ok(filter) = tracing_subscriber::EnvFilter::try_from_default_env() {
        tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_writer(std::io::stderr)
            .init();
    }
    let policy = match fault_policy {
        RandomFaultPolicy::Windows => "",
        RandomFaultPolicy::Continuous => " --chaos",
        RandomFaultPolicy::Payments => " --chaos-payments",
    };
    let lsp_flag = if lsp { "" } else { " --no-lsp" };
    let profile_flag = effective_profile
        .map(|p| format!(" --fault-profile {}", p.as_str()))
        .unwrap_or_default();
    let budget_flag = match probe_budget {
        ProbeBudget::Full => String::new(),
        other => format!(" --probe-budget {}", other.cli_value()),
    };
    eprintln!(
        "fiber-dst random {seed} --payments {payments} --phases {phases}{policy}{lsp_flag}{profile_flag}{budget_flag}"
    );
    let schedule_filter =
        (only_payments.is_some() || only_faults.is_some()).then_some(ScheduleFilter {
            allowed_payment_indices: only_payments,
            allowed_fault_indices: only_faults,
        });
    let (output, _) = with_probe_budget(probe_budget, || {
        with_trace_mode(trace_mode, || {
            with_schedule_filter(schedule_filter, || {
                with_fault_profile_override(effective_profile, || {
                    run_with_report(
                        Scenario::Random {
                            payments,
                            phases,
                            fault_policy,
                            lsp,
                        },
                        seed,
                    )
                })
            })
        })
    });
    let output = output?;
    if trace_mode != TraceMode::Digest {
        for event in &output.trace {
            println!("{event}");
        }
    }
    if let Some(path) = report_json {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("create report dir {}", parent.display()))?;
            }
        }
        std::fs::write(&path, serde_json::to_string_pretty(&output.report)?)
            .with_context(|| format!("write report JSON {}", path.display()))?;
    }
    if assert_coverage {
        output.report.assert_coverage()?;
    }
    Ok(())
}

#[cfg(target_arch = "wasm32")]
fn main() {}
