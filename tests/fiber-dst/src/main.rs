#[cfg(not(target_arch = "wasm32"))]
fn main() -> anyhow::Result<()> {
    use anyhow::{bail, Context};
    use fiber_dst::{
        load_corpus, parse_fixture_scenario, run_coverage_fixture, run_with_report,
        shrink_random_seed, shrink_random_seed_ddmin, with_fault_profile_override,
        with_schedule_filter, FaultProfile, RandomFaultPolicy, Scenario, ScheduleFilter,
    };
    use std::collections::BTreeSet;
    use std::path::PathBuf;

    const USAGE: &str = "\
usage:
  fiber-dst random [seed] [--payments N] [--phases N] [--chaos | --chaos-payments] [--no-lsp] [--fault-profile P] [--only-payments CSV] [--only-faults CSV] [--report-json PATH] [--assert-coverage]
  fiber-dst fixture <name> [seed] [--report-json PATH] [--assert-coverage]
  fiber-dst shrink <seed> [--payments N] [--phases N] [--chaos | --chaos-payments] [--no-lsp] [--ddmin]
  fiber-dst sweep <runs> [start-seed] [--payments N] [--phases N] [--chaos | --chaos-payments] [--no-lsp]
  fiber-dst corpus [PATH] [--fixtures-only] [--skip-pending] [--assert-coverage]";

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
        Some("corpus") => "corpus",
        Some("--help" | "-h") => {
            println!("{USAGE}");
            return Ok(());
        }
        _ => bail!("{USAGE}"),
    };

    if subcommand == "fixture" {
        let name = args.next().context("fixture requires a scenario <name>")?;
        let mut seed: Option<u64> = None;
        let mut report_json: Option<PathBuf> = None;
        let mut assert_coverage = false;
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--report-json" => {
                    report_json = Some(PathBuf::from(
                        args.next().context("provide a path for --report-json")?,
                    ));
                }
                "--assert-coverage" => {
                    assert_coverage = true;
                }
                "--help" | "-h" => {
                    println!("{USAGE}");
                    return Ok(());
                }
                _ if !arg.starts_with('-') && seed.is_none() => {
                    seed = Some(
                        arg.parse::<u64>()
                            .with_context(|| format!("invalid seed {arg}"))?,
                    );
                }
                _ => bail!("unexpected argument {arg}\n{USAGE}"),
            }
        }
        let seed = seed.unwrap_or(42);
        let output = match run_coverage_fixture(&name, seed)? {
            Some(output) => output,
            None => run_with_report(parse_fixture_scenario(&name)?, seed)?,
        };
        for event in &output.trace {
            println!("{event}");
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
        for arg in args {
            match arg.as_str() {
                "--fixtures-only" => fixtures_only = true,
                "--skip-pending" => skip_pending = true,
                "--assert-coverage" => assert_coverage = true,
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
        eprintln!(
            "fiber-dst corpus: running {} entries from {}",
            selected.len(),
            corpus_path.display()
        );
        for entry in selected {
            if skip_pending {
                if let Some(pr) = &entry.pending_pr {
                    println!("SKIP {} (pending-pr:{pr})", entry.label);
                    continue;
                }
            }
            eprintln!("  replaying {} ({})", entry.label, entry.note);
            let output = run_with_report(entry.scenario, entry.seed)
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

    let mut seed = None;
    let mut sweep_runs: Option<usize> = None;
    let mut payments = 128;
    let mut phases = 8;
    let mut fault_policy = RandomFaultPolicy::Windows;
    let mut lsp = true;
    let mut ddmin = false;
    let mut fault_profile_override: Option<FaultProfile> = None;
    let mut only_payments: Option<BTreeSet<usize>> = None;
    let mut only_faults: Option<BTreeSet<usize>> = None;
    let mut report_json: Option<PathBuf> = None;
    let mut assert_coverage = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--payments" => {
                payments = args
                    .next()
                    .context("provide a value for --payments")?
                    .parse()
                    .context("invalid value for --payments")?;
            }
            "--phases" => {
                phases = args
                    .next()
                    .context("provide a value for --phases")?
                    .parse()
                    .context("invalid value for --phases")?;
            }
            "--chaos" => {
                fault_policy = RandomFaultPolicy::Continuous;
            }
            "--chaos-payments" => {
                fault_policy = RandomFaultPolicy::Payments;
            }
            "--no-lsp" => {
                lsp = false;
            }
            "--ddmin" => {
                ddmin = true;
            }
            "--fault-profile" => {
                let raw = args.next().context("provide a value for --fault-profile")?;
                fault_profile_override = Some(FaultProfile::parse(&raw)?);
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
            "--report-json" => {
                report_json = Some(PathBuf::from(
                    args.next().context("provide a path for --report-json")?,
                ));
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
                seed = Some(
                    arg.parse::<u64>()
                        .with_context(|| format!("invalid seed {arg}"))?,
                );
            }
            _ => bail!("unexpected argument {arg}\n{USAGE}"),
        }
    }

    if subcommand == "sweep" {
        let runs = sweep_runs.context("sweep requires <runs>")?;
        let start_seed = seed.unwrap_or(1);
        let policy_flag = match fault_policy {
            RandomFaultPolicy::Windows => "",
            RandomFaultPolicy::Continuous => " --chaos",
            RandomFaultPolicy::Payments => " --chaos-payments",
        };
        let lsp_flag = if lsp { "" } else { " --no-lsp" };
        let mut carried_zero_hits: Vec<String> = Vec::new();
        let mut aggregate_zero_hits: Option<std::collections::BTreeSet<String>> = None;
        let mut passed = 0usize;
        let mut failed = 0usize;
        for idx in 0..runs {
            let cur_seed = start_seed.wrapping_add(idx as u64);
            let chosen_profile = FaultProfile::choose_coverage_guided(cur_seed, &carried_zero_hits);
            let cmd = format!(
                "fiber-dst random {cur_seed} --payments {payments} --phases {phases}{policy_flag}{lsp_flag} --fault-profile {}",
                chosen_profile.as_str()
            );
            let res = with_fault_profile_override(Some(chosen_profile), || {
                run_with_report(
                    Scenario::Random {
                        payments,
                        phases,
                        fault_policy,
                        lsp,
                    },
                    cur_seed,
                )
            });
            match res {
                Ok(output) => {
                    passed += 1;
                    carried_zero_hits = output
                        .report
                        .zero_hit_probes()
                        .into_iter()
                        .map(str::to_owned)
                        .collect();
                    let cur_zero_set: std::collections::BTreeSet<String> =
                        carried_zero_hits.iter().cloned().collect();
                    aggregate_zero_hits = Some(match aggregate_zero_hits {
                        Some(prev) => prev.intersection(&cur_zero_set).cloned().collect(),
                        None => cur_zero_set,
                    });
                    println!(
                        "PASS seed={cur_seed} profile={} zero_hits={} state_digest={}",
                        chosen_profile.as_str(),
                        carried_zero_hits.len(),
                        output.report.state_digest
                    );
                }
                Err(err) => {
                    failed += 1;
                    eprintln!("FAIL {cmd}\n  error: {}", err.root_cause());
                }
            }
        }
        let aggregate_zero_hits: Vec<String> = aggregate_zero_hits
            .unwrap_or_default()
            .into_iter()
            .collect();
        println!(
            "SWEEP summary: passed={passed} failed={failed} total={runs} aggregate_zero_hits={aggregate_zero_hits:?}"
        );
        if failed > 0 {
            bail!("sweep finished with {failed} failing seed(s)");
        }
        if assert_coverage && !aggregate_zero_hits.is_empty() {
            bail!("sweep aggregate coverage gate failed: zero_hit_probes={aggregate_zero_hits:?}");
        }
        return Ok(());
    }

    if subcommand == "shrink" {
        let seed = seed.context("shrink requires an explicit numeric <seed>")?;
        if ddmin {
            let shrunk = shrink_random_seed_ddmin(seed, payments, phases, fault_policy, lsp)?;
            println!("minimal_command: {}", shrunk.cli_command());
            println!("attempts: {}", shrunk.base.attempts + shrunk.ddmin_attempts);
            println!("payment_indices: {:?}", shrunk.payment_indices);
            println!("fault_indices: {:?}", shrunk.fault_indices);
            println!("error: {}", shrunk.base.error);
        } else {
            let shrunk = shrink_random_seed(seed, payments, phases, fault_policy, lsp)?;
            println!("minimal_command: {}", shrunk.cli_command());
            println!("attempts: {}", shrunk.attempts);
            println!("error: {}", shrunk.error);
        }
        return Ok(());
    }

    let seed = seed.unwrap_or_else(rand::random);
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
    let profile_flag = fault_profile_override
        .map(|p| format!(" --fault-profile {}", p.as_str()))
        .unwrap_or_default();
    eprintln!(
        "fiber-dst random {seed} --payments {payments} --phases {phases}{policy}{lsp_flag}{profile_flag}"
    );
    let schedule_filter =
        (only_payments.is_some() || only_faults.is_some()).then_some(ScheduleFilter {
            allowed_payment_indices: only_payments,
            allowed_fault_indices: only_faults,
        });
    let (output, _) = with_schedule_filter(schedule_filter, || {
        with_fault_profile_override(fault_profile_override, || {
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
    });
    let output = output?;
    for event in &output.trace {
        println!("{event}");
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
